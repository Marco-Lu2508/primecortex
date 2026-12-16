//! ACE-style evolving playbook (arXiv:2510.04618).
//!
//! The playbook is a structured list of bullet entries
//! (`id, heading, bullet, helpful/harmful counters, updated_at`)
//! persisted as `kind = lesson` memory entries tagged `playbook`
//! (text format: `heading: bullet`). Three roles stay separate:
//!
//! - **Generator** (the agent) *uses* the playbook: it is rendered
//!   into the system prompt at turn start ([`render_playbook`]).
//! - **Reflector** *distills* lessons from a run into candidate
//!   bullets ([`distill_lessons`] — provider-assisted with a
//!   deterministic template fallback).
//! - **Curator** *merges* deterministically as a **delta** (never a
//!   monolithic rewrite): existing bullets survive untouched unless
//!   a candidate duplicates them (counters merge) or contradicts
//!   them (harmful counter rises).
//!
//! Grow-and-refine: when the playbook exceeds `max_entries` or
//! `max_chars`, duplicates merge by normalized bullet text and
//! bullets with `harmful >= 2` are pruned (harmful > helpful also
//! prunes). Helpful/harmful counters persist in the entry text
//! suffix (`[helpful=H harmful=X]`) so no schema change is needed;
//! the store round-trips them.

use primecortex_types::{MemoryEntry, MemoryKind, Result};
use std::collections::{HashMap, HashSet};

/// Playbook entries carry this tag.
pub const PLAYBOOK_TAG: &str = "playbook";
/// Grow-and-refine triggers when the entry count exceeds this.
pub const PLAYBOOK_MAX_ENTRIES: usize = 40;
/// … or the rendered playbook exceeds this many chars.
pub const PLAYBOOK_MAX_CHARS: usize = 8_000;
/// Bullets with harmful count at/above this are pruned.
pub const PLAYBOOK_HARMFUL_PRUNE: i32 = 2;
/// Hard `max_tokens` cap for playbook distillation calls (LEARN-11):
/// the distributor drafts at most 3 short bullets — never unbounded.
pub const PLAYBOOK_DISTILL_MAX_TOKENS: u32 = 400;

/// One playbook bullet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybookEntry {
    /// Entry id (memory entry id; empty for fresh candidates).
    pub id: String,
    /// Heading (section label, e.g. `Testing`).
    pub heading: String,
    /// Bullet text.
    pub bullet: String,
    /// Times this bullet helped.
    pub helpful: i32,
    /// Times this bullet hurt.
    pub harmful: i32,
    /// Unix seconds of last update.
    pub updated_at: i64,
}

impl PlaybookEntry {
    /// Render one entry as `heading: bullet [helpful=H harmful=X]`.
    #[must_use]
    pub fn render_line(&self) -> String {
        format!(
            "{}: {} [helpful={} harmful={}]",
            self.heading, self.bullet, self.helpful, self.harmful
        )
    }

    /// Parse a stored entry rendered by [`PlaybookEntry::render_line`]
    /// (legacy plain bullets without counters parse with 0/0).
    #[must_use]
    pub fn parse(stored_id: &str, text: &str, updated_at: i64) -> Self {
        let (body, helpful, harmful) = parse_counters(text);
        let (heading, bullet) = match body.split_once(':') {
            Some((h, b)) => (h.trim().to_owned(), b.trim().to_owned()),
            None => (String::new(), body.trim().to_owned()),
        };
        Self {
            id: stored_id.to_owned(),
            heading,
            bullet,
            helpful,
            harmful,
            updated_at,
        }
    }

    /// Normalized key for duplicate detection.
    #[must_use]
    pub fn dedupe_key(&self) -> String {
        format!(
            "{}|{}",
            self.heading.to_lowercase(),
            crate::rank::normalize_text(&self.bullet)
        )
    }
}

fn parse_counters(text: &str) -> (String, i32, i32) {
    let mut helpful = 0i32;
    let mut harmful = 0i32;
    let mut body = text.trim().to_owned();
    if let Some(open) = body.rfind("[helpful=") {
        // SAFETY-UTF8: `open` is the byte index of `[helpful=` in `body`
        // per `rfind` on the same string.
        #[allow(clippy::string_slice)]
        let rest = &body[open..];
        if let Some(close) = rest.find(']') {
            // SAFETY-UTF8: `rest[1..=close - 1]` skips the ASCII `[`
            // and stops before the ASCII `]` found by `find`.
            #[allow(clippy::string_slice)]
            let inside = &rest[1..=close - 1]; // without [ and ]
            for token in inside.split_whitespace() {
                if let Some(v) = token.strip_prefix("helpful=") {
                    helpful = v.parse().unwrap_or(0);
                }
                if let Some(v) = token.strip_prefix("harmful=") {
                    harmful = v.parse().unwrap_or(0);
                }
            }
            // SAFETY-UTF8: `open` per `rfind` on `body`; `close + 1`
            // crosses the ASCII `]` in `rest`.
            #[allow(clippy::string_slice)]
            // SAFETY-UTF8: `close` crosses the ASCII `]` found in `rest`;
            // `open` is a boundary per `rfind` on `body`.
            let before_open = {
                #[allow(clippy::string_slice)]
                &body[..open]
            };
            let after_close = {
                #[allow(clippy::string_slice)]
                &body[open + close + 1..]
            };
            body = format!("{before_open}{after_close}");
            body = body.trim().to_owned();
        }
    }
    (body, helpful, harmful)
}

/// Load the playbook from the store (tagged lessons, oldest first).
pub fn load_playbook(store: &crate::store::MemoryStore) -> Result<Vec<PlaybookEntry>> {
    let mut q = crate::rank::RecallQuery::at("", chrono::Utc::now().timestamp());
    q.tags = vec![PLAYBOOK_TAG.to_owned()];
    let hits = store.recall_scored(&q, 100)?;
    let mut out: Vec<PlaybookEntry> = hits
        .iter()
        // LEARN-9: quarantined entries (written after untrusted
        // content, awaiting human confirmation) never render as
        // playbook bullets.
        .filter(|h| {
            !h.entry
                .tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case("quarantined"))
        })
        .map(|h| PlaybookEntry::parse(&h.entry.id.to_string(), &h.entry.text, h.entry.last_used_at))
        .collect();
    out.sort_by(|a, b| a.updated_at.cmp(&b.updated_at).then(a.id.cmp(&b.id)));
    Ok(out)
}

/// Save one playbook entry back (update if it has an id and exists,
/// else insert). Counters are encoded in the text suffix.
pub fn save_playbook_entry(
    store: &crate::store::MemoryStore,
    entry: &PlaybookEntry,
) -> Result<String> {
    let mut memory = MemoryEntry::new(MemoryKind::Lesson, entry.render_line());
    memory.created_at = entry.updated_at;
    memory.last_used_at = entry.updated_at;
    if !entry.id.is_empty()
        && let Ok(Some(existing)) = store.get(&entry.id)
    {
        memory.id = existing.id;
        memory.created_at = existing.created_at;
    }
    if !memory.tags.iter().any(|t| t == PLAYBOOK_TAG) {
        memory.tags.push(PLAYBOOK_TAG.to_owned());
    }
    memory.importance = Some(6);
    store.upsert(&memory)
}

/// Record a run outcome for the playbook bullets the agent actually
/// used: bump the helpful (`helpful = true`) or harmful
/// (`helpful = false`) counter encoded in each affected entry's text
/// suffix (`[helpful=H harmful=X]`, see [`parse_counters`] /
/// [`PlaybookEntry::render_line`]) and persist it.
///
/// Unknown (or empty) bullet ids are ignored; a duplicated id in
/// `bullet_ids` counts once. Bumps run as documented sequential
/// operations (one store transaction per bullet via `upsert`), so
/// a failure mid-call leaves earlier bullets bumped.
/// Only the text suffix and `last_used_at` change; confidence,
/// embedding, utility and validity fields of the stored entry are
/// preserved (the loaded entry is re-upserted, not rebuilt).
///
/// Returns how many entries were updated. The raised counters feed
/// the existing grow-and-refine logic: [`prune_playbook`] drops
/// bullets at `harmful >= PLAYBOOK_HARMFUL_PRUNE` (or harmful >
/// helpful), so harmful outcomes eventually prune bad bullets.
pub fn record_playbook_outcome(
    store: &crate::store::MemoryStore,
    bullet_ids: &[String],
    helpful: bool,
) -> Result<usize> {
    let now = chrono::Utc::now().timestamp();
    let mut updated = 0usize;
    let mut seen: HashSet<&str> = HashSet::new();
    for id in bullet_ids {
        if id.is_empty() || !seen.insert(id.as_str()) {
            continue;
        }
        let Some(mut existing) = store.get(id)? else {
            continue; // unknown bullet ids are ignored by design
        };
        let mut bullet = PlaybookEntry::parse(id, &existing.text, existing.last_used_at);
        if helpful {
            bullet.helpful += 1;
        } else {
            bullet.harmful += 1;
        }
        existing.text = bullet.render_line();
        existing.last_used_at = now;
        store.upsert(&existing)?;
        updated += 1;
    }
    Ok(updated)
}

/// Render the playbook as a system-prompt section (grouped by heading,
/// newest last). Empty playbook → empty string.
#[must_use]
pub fn render_playbook(entries: &[PlaybookEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\n## Playbook (evolving lessons)\n");
    let mut last_heading = String::new();
    for entry in entries {
        if entry.heading != last_heading {
            if !entry.heading.is_empty() {
                out.push_str(&format!("\n### {}\n", entry.heading));
            }
            last_heading = entry.heading.clone();
        }
        out.push_str(&format!("- {}\n", entry.bullet));
        if out.len() > PLAYBOOK_MAX_CHARS {
            out.push_str("[... playbook truncated ...]\n");
            break;
        }
    }
    out
}

/// Whether grow-and-refine should run (count or size over threshold).
#[must_use]
pub fn needs_refine(entries: &[PlaybookEntry]) -> bool {
    if entries.len() > PLAYBOOK_MAX_ENTRIES {
        return true;
    }
    entries.iter().map(|e| e.render_line().len()).sum::<usize>() > PLAYBOOK_MAX_CHARS
}

/// Curator delta merge: fold `candidates` into `existing`
/// deterministically. Duplicates (same normalized heading+bullet)
/// merge counters into the existing entry; contradicting candidates
/// (same heading, opposite polarity per the rank heuristic) raise
/// the existing entry's harmful counter; everything else appends.
/// Existing entries are never rewritten wholesale — the delta model.
///
/// Returns `(merged, added, merged_count, contradicted)`.
#[must_use]
pub fn curator_merge(
    existing: &[PlaybookEntry],
    candidates: &[PlaybookEntry],
) -> (Vec<PlaybookEntry>, usize, usize, usize) {
    let mut out: Vec<PlaybookEntry> = existing.to_vec();
    let mut added = 0usize;
    let mut merged_count = 0usize;
    let mut contradicted = 0usize;
    for cand in candidates {
        let key = cand.dedupe_key();
        if let Some(slot) = out.iter_mut().find(|e| e.dedupe_key() == key) {
            slot.helpful += cand.helpful;
            slot.harmful += cand.harmful;
            slot.updated_at = slot.updated_at.max(cand.updated_at);
            merged_count += 1;
            continue;
        }
        // Contradiction: same heading, opposite polarity, token overlap.
        let mut hit: Option<usize> = None;
        for (idx, entry) in out.iter().enumerate() {
            if entry.heading.eq_ignore_ascii_case(&cand.heading)
                && crate::rank::texts_contradict(&entry.bullet, &cand.bullet)
            {
                hit = Some(idx);
                break;
            }
        }
        if let Some(idx) = hit {
            out[idx].harmful += 1;
            out[idx].updated_at = out[idx].updated_at.max(cand.updated_at);
            contradicted += 1;
            continue;
        }
        out.push(cand.clone());
        added += 1;
    }
    (out, added, merged_count, contradicted)
}

/// Grow-and-refine prune: drop duplicates (merge counters into the
/// first), bullets with `harmful >= PLAYBOOK_HARMFUL_PRUNE`, and
/// bullets where harmful exceeds helpful. Returns `(kept, removed)`
/// where `removed = input - kept` (merged duplicates count as
/// removed rows, pruned bullets count too).
#[must_use]
pub fn prune_playbook(entries: &[PlaybookEntry]) -> (Vec<PlaybookEntry>, usize) {
    let mut by_key: HashMap<String, PlaybookEntry> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for entry in entries {
        let key = entry.dedupe_key();
        match by_key.get_mut(&key) {
            Some(slot) => {
                slot.helpful += entry.helpful;
                slot.harmful += entry.harmful;
                slot.updated_at = slot.updated_at.max(entry.updated_at);
            }
            None => {
                order.push(key.clone());
                by_key.insert(key, entry.clone());
            }
        }
    }
    let before = entries.len();
    let kept: Vec<PlaybookEntry> = order
        .into_iter()
        .filter_map(|k| by_key.remove(&k))
        .filter(|e| e.harmful < PLAYBOOK_HARMFUL_PRUNE && e.harmful <= e.helpful)
        .collect();
    let removed = before.saturating_sub(kept.len());
    (kept, removed)
}

/// Persist a merged/pruned playbook: upsert survivors, delete pruned
/// ids that no longer exist. Returns the surviving entry count.
pub fn persist_playbook(
    store: &crate::store::MemoryStore,
    entries: &[PlaybookEntry],
) -> Result<usize> {
    let keep_ids: std::collections::HashSet<String> = entries
        .iter()
        .map(|e| e.id.clone())
        .filter(|i| !i.is_empty())
        .collect();
    for entry in entries {
        save_playbook_entry(store, entry)?;
    }
    // Delete stale playbook rows not in the surviving set.
    let current = load_playbook(store)?;
    for old in &current {
        if !keep_ids.contains(&old.id)
            && !entries.iter().any(|e| e.dedupe_key() == old.dedupe_key())
        {
            let _ = store.delete(&old.id);
        }
    }
    Ok(entries.len())
}

/// Reflector step: distill candidate bullets from a transcript tail.
/// With a provider the model drafts `heading: bullet` lines; without,
/// a deterministic single-bullet template names the outcome. Pure
/// (no store writes) — the Curator decides what lands.
pub async fn distill_lessons(
    transcript_tail: &str,
    outcome: &str,
    provider: Option<&std::sync::Arc<dyn primecortex_provider::Provider>>,
) -> Vec<PlaybookEntry> {
    let now = chrono::Utc::now().timestamp();
    if let Some(provider) = provider {
        let req = primecortex_provider::CompletionRequest {
            system: "You distill playbook bullets (ACE style). Output at most 3 lines, \
                     each `Heading: bullet` (one concrete, reusable lesson). \
                     No preamble, no numbering."
                .to_owned(),
            messages: vec![primecortex_types::Message::user(format!(
                "Outcome: {outcome}\nTranscript:\n{transcript_tail}"
            ))],
            tools: Vec::new(),
            reasoning_effort: String::new(), // provider default (never hardcode max)
            max_tokens: Some(PLAYBOOK_DISTILL_MAX_TOKENS),
            response_format: None,
        };
        if let Ok(mut stream) = provider.stream(req).await {
            use futures::StreamExt as _;
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                match event {
                    Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => text.push_str(&t),
                    Ok(_) => {}
                    Err(_) => {
                        text.clear();
                        break;
                    }
                }
            }
            let parsed: Vec<PlaybookEntry> = text
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(3)
                .map(|l| {
                    let cleaned = l.trim().trim_start_matches(['-', '*', '•', ' ']);
                    PlaybookEntry::parse("", cleaned, now)
                })
                .filter(|e| !e.bullet.is_empty())
                .collect();
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    vec![PlaybookEntry {
        id: String::new(),
        heading: "Lessons".to_owned(),
        bullet: format!(
            "Outcome was {outcome}; review the transcript and repeat the successful move."
        ),
        helpful: 0,
        harmful: 0,
        updated_at: now,
    }]
}

/// Full curator cycle: load → merge candidates (delta) → refine if
/// over threshold → persist. Returns `(kept, added, merged, pruned)`.
pub fn curator_cycle(
    store: &crate::store::MemoryStore,
    candidates: &[PlaybookEntry],
) -> Result<(usize, usize, usize, usize)> {
    // LEARN-11: boilerplate candidates (the no-provider template
    // fallback above all) are never merged or persisted — the same
    // specificity gate the lesson store applies. Non-boilerplate
    // verdicts (too short / ungrounded short bullets) stay allowed:
    // the gate here refuses only template prose, exactly the text
    // the lesson specificity gate exists to reject.
    let candidates: Vec<PlaybookEntry> = candidates
        .iter()
        .filter(|c| {
            let verdict = crate::lessons::check_lesson_specificity(&c.bullet, "", None);
            !verdict.reason.starts_with("boilerplate_phrase:")
        })
        .cloned()
        .collect();
    let existing = load_playbook(store)?;
    let (merged, added, merged_count, _contradicted) = curator_merge(&existing, &candidates);
    let (final_entries, pruned) = if needs_refine(&merged) {
        prune_playbook(&merged)
    } else {
        (merged, 0)
    };
    let kept = persist_playbook(store, &final_entries)?;
    Ok((kept, added, merged_count, pruned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use std::sync::Arc;

    fn entry(heading: &str, bullet: &str, helpful: i32, harmful: i32) -> PlaybookEntry {
        PlaybookEntry {
            id: String::new(),
            heading: heading.to_owned(),
            bullet: bullet.to_owned(),
            helpful,
            harmful,
            updated_at: 1_700_000_000,
        }
    }

    #[test]
    fn delta_merge_preserves_existing_entries() {
        let existing = vec![
            entry("Testing", "run the failing test 20 times first", 3, 0),
            entry("Deploy", "deploy on friday mornings", 1, 0),
        ];
        let candidates = vec![entry("Testing", "isolate the race with logs", 0, 0)];
        let (merged, added, merged_count, contradicted) = curator_merge(&existing, &candidates);
        assert_eq!(merged.len(), 3);
        assert_eq!(added, 1);
        assert_eq!(merged_count, 0);
        assert_eq!(contradicted, 0);
        // Existing bullets survive verbatim (delta, not rewrite).
        assert!(merged.iter().any(|e| e.bullet.contains("20 times")));
        assert!(merged.iter().any(|e| e.bullet.contains("friday mornings")));
    }

    #[test]
    fn grow_and_refine_deduplicates_and_merges_counters() {
        let entries = vec![
            entry("Testing", "Run the failing test 20 times first!", 2, 0),
            entry("testing", "run the failing test 20 times first", 1, 0),
            entry("Deploy", "ship it", 0, 0),
        ];
        let (kept, removed) = prune_playbook(&entries);
        assert_eq!(kept.len(), 2);
        assert_eq!(
            removed, 1,
            "one duplicate merged away (counted as removed pre-dedupe? see below)"
        );
        let merged_entry = kept
            .iter()
            .find(|e| e.bullet.contains("20 times"))
            .expect("merged");
        assert_eq!(merged_entry.helpful, 3);
    }

    #[test]
    fn harmful_bullets_are_pruned() {
        let entries = vec![
            entry("Testing", "good bullet", 5, 0),
            entry("Testing", "bad bullet hurts", 0, 2),
            entry("Testing", "controversial bullet", 1, 2),
        ];
        let (kept, removed) = prune_playbook(&entries);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].bullet, "good bullet");
        assert_eq!(removed, 2);
    }

    #[tokio::test]
    async fn distill_with_fake_provider_yields_bullets() {
        let provider: Arc<dyn primecortex_provider::Provider> = Arc::new(FakeProvider::text_only(
            "Testing: reproduce first\nDeploy: tag the release",
        ));
        let bullets = distill_lessons("transcript tail", "success", Some(&provider)).await;
        assert_eq!(bullets.len(), 2);
        assert_eq!(bullets[0].heading, "Testing");
        assert!(bullets[1].bullet.contains("tag the release"));
    }

    /// Capturing provider stub: records the request, replies fixed.
    struct CapturingProvider {
        reply: String,
        captured: Arc<std::sync::Mutex<Vec<primecortex_provider::CompletionRequest>>>,
    }

    #[async_trait::async_trait]
    impl primecortex_provider::Provider for CapturingProvider {
        fn slug(&self) -> &str {
            "capturing"
        }
        fn default_model(&self) -> &str {
            "capturing-model"
        }
        async fn stream(
            &self,
            req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            self.captured.lock().expect("capture lock").push(req);
            let events = vec![
                Ok(primecortex_provider::ProviderEvent::TextDelta(
                    self.reply.clone(),
                )),
                Ok(primecortex_provider::ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    // LEARN-11: the distributor side-call is token-capped like the
    // reflector (never unbounded), and the no-provider template
    // fallback is never persisted as an injectable bullet.
    #[tokio::test]
    async fn distill_provider_call_is_token_capped() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn primecortex_provider::Provider> = Arc::new(CapturingProvider {
            reply: "Testing: reproduce first\nDeploy: tag the release".to_owned(),
            captured: Arc::clone(&captured),
        });
        let bullets = distill_lessons("transcript tail", "success", Some(&provider)).await;
        assert_eq!(bullets.len(), 2);
        let captured = captured.lock().expect("capture lock");
        assert_eq!(captured.len(), 1);
        assert_eq!(
            captured[0].max_tokens,
            Some(PLAYBOOK_DISTILL_MAX_TOKENS),
            "distiller call must be capped at {PLAYBOOK_DISTILL_MAX_TOKENS} tokens"
        );
    }

    #[tokio::test]
    async fn curator_cycle_never_persists_boilerplate_template() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        // No provider: the deterministic template fallback.
        let candidates = distill_lessons("transcript tail", "success", None).await;
        assert_eq!(candidates.len(), 1);
        assert!(
            candidates[0].bullet.contains("review the transcript"),
            "fixture is the forbidden template: {}",
            candidates[0].bullet
        );
        let (_kept, _added, _merged, _pruned) =
            curator_cycle(&store, &candidates).expect("curator cycle");
        let loaded = load_playbook(&store).expect("load playbook");
        assert!(
            loaded.is_empty(),
            "boilerplate template must never persist as a bullet: {loaded:?}"
        );
    }

    #[test]
    fn render_and_counter_round_trip() {
        let e = entry("Testing", "run it 20 times", 4, 1);
        let line = e.render_line();
        let back = PlaybookEntry::parse("id-1", &line, 42);
        assert_eq!(back.heading, "Testing");
        assert_eq!(back.bullet, "run it 20 times");
        assert_eq!(back.helpful, 4);
        assert_eq!(back.harmful, 1);
        let section = render_playbook(&[e]);
        assert!(section.contains("## Playbook"), "{section}");
        assert!(section.contains("run it 20 times"), "{section}");
    }

    #[test]
    fn record_playbook_outcome_bumps_counters_and_prune_reacts() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let good_id = save_playbook_entry(
            &store,
            &entry("Testing", "run the failing test first", 0, 0),
        )
        .expect("save good");
        let bad_id =
            save_playbook_entry(&store, &entry("Deploy", "deploy blindly on friday", 0, 0))
                .expect("save bad");

        // Helpful outcome on the good bullet (duplicated id counts
        // once, unknown id is ignored, empty id is ignored).
        let unknown = "00000000-0000-0000-0000-000000000099".to_owned();
        let updated = record_playbook_outcome(
            &store,
            &[
                good_id.clone(),
                good_id.clone(),
                unknown.clone(),
                String::new(),
            ],
            true,
        )
        .expect("record helpful");
        assert_eq!(updated, 1, "only the known, de-duplicated bullet counts");

        // Two harmful outcomes on the bad bullet.
        assert_eq!(
            record_playbook_outcome(&store, std::slice::from_ref(&bad_id), false)
                .expect("harmful 1"),
            1
        );
        assert_eq!(
            record_playbook_outcome(&store, std::slice::from_ref(&bad_id), false)
                .expect("harmful 2"),
            1
        );

        let loaded = load_playbook(&store).expect("load");
        let good = loaded
            .iter()
            .find(|b| b.id == good_id)
            .expect("good loaded");
        assert_eq!(good.helpful, 1);
        assert_eq!(good.harmful, 0);
        let bad = loaded.iter().find(|b| b.id == bad_id).expect("bad loaded");
        assert_eq!(bad.helpful, 0);
        assert_eq!(bad.harmful, 2);

        // The prune threshold reacts to the recorded harmful count.
        let (kept, removed) = prune_playbook(&loaded);
        assert_eq!(removed, 1);
        assert!(kept.iter().any(|b| b.id == good_id), "good bullet survives");
        assert!(
            !kept.iter().any(|b| b.id == bad_id),
            "harmful >= 2 bullet is pruned"
        );

        // Unknown-only outcome is a no-op, not an error.
        assert_eq!(
            record_playbook_outcome(&store, &[unknown], true).expect("unknown only"),
            0
        );
    }
}
