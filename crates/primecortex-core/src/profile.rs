//! Automatic user/infra profile extraction: after a (non-cancelled)
//! turn, the Reviewer provider is asked ONCE for explicitly stated,
//! durable facts about the user/project/infrastructure (preferences,
//! standing rules, hosts, stacks) as a small JSON array. Parsed
//! facts are persisted as `Fact`/`Preference` [`MemoryEntry`]s in the
//! memory store (tag `profile`), deduplicated by the store's own
//! normalized-text rule.
//!
//! Pattern (Mem0-v3-style, ADD-only):
//! - Existing entries are NEVER overwritten or deleted by the
//!   extractor. New facts are only added; a contradicting new fact
//!   links `supersedes` → old entry and lowers the old confidence
//!   (see [`persist_profile_facts`]) instead of deleting anything.
//! - Before extraction, the top related existing memories (FTS over
//!   transcript keywords, [`MemoryStore::recall_scored`]) are given
//!   to the model as dedup context, so it does not re-emit them.
//! - Entity tags: capitalized names/phrases and quoted terms from
//!   the fact text (pure heuristic, [`extract_entities`], no extra
//!   LLM call) become `entity:<name>` tags, so later entity-boost
//!   recall can find the fact again. Links: at most 2 semantic
//!   links per new fact to existing entries sharing an entity tag
//!   or high text overlap (`supports`, A-MEM-light — no evolution
//!   of old texts).
//! - Nudge (Hermes-style): extraction does not run every turn — see
//!   `AgentConfig::profile_nudge_interval` in [`crate::agent`]
//!   (default every 10 completed turns, immediately on failure
//!   turns). An empty extractor result is valid output, never
//!   forced into fabricated facts.
//!
//! Honest framing (Mem0 / Generative-Agents style extractor, no fake
//! output): only what the user explicitly said in the transcript tail
//! may be extracted — nothing is invented, no transient small talk,
//! no secrets/passwords/keys. If the model answer is not parseable
//! JSON, nothing is persisted (empty Vec, no panic, no fabricated
//! fallback). In fake mode the deterministic fake provider's reply is
//! not JSON, so extraction is a no-op by construction.
//!
//! Honest limits: no bi-temporal `valid_at`/`invalid_at` (Zep-style)
//! — only `created_at`/`last_used_at` + confidence; `superseded` is a
//! tag + graph edge, not a temporal validity interval. No
//! sleep-time/background agent — extraction runs synchronously
//! best-effort after the turn. No Letta-style memory blocks with
//! char limits — profile preferences surface via normal
//! prompt rendering ([`render_profile_preferences`], capped) plus
//! ordinary recall.
//!
//! Wiring lives in [`crate::agent`]: `reflect_after_turn` runs the
//! extractor best-effort after reflection when `profile_store` and a
//! `reflector_provider` are configured; errors never fail the turn.
//! `PRIMECORTEX_LEARNING=0` (CLI) leaves `profile_store` unset.

use primecortex_memory::{MemoryStore, RelationKind};
use primecortex_types::{MemoryEntry, MemoryKind, Message};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Cap on extracted facts per turn (keeps one chatty model reply from
/// flooding the profile).
pub const MAX_PROFILE_FACTS_PER_TURN: usize = 8;
/// Char cap per extracted fact text (after trimming).
pub const MAX_PROFILE_FACT_CHARS: usize = 500;
/// Existing fact/preference texts handed to the extractor for dedup.
pub const MAX_EXISTING_PROFILE_FACTS: usize = 50;
/// Confidence assigned to profile facts (model-extracted, unconfirmed).
pub const PROFILE_FACT_CONFIDENCE: f32 = 0.7;
/// Tag marking profile-extracted entries.
pub const PROFILE_TAG: &str = "profile";
/// Tag prefix for heuristic entity tags (`entity:<name>`).
pub const ENTITY_TAG_PREFIX: &str = "entity:";
/// Tag marking an entry a newer fact supersedes (ADD-only: the old
/// row is kept, tagged + confidence-lowered, never deleted).
pub const SUPERSEDED_TAG: &str = "superseded";
/// Max heuristic entity tags per fact.
pub const MAX_ENTITIES_PER_FACT: usize = 5;
/// Max semantic graph links created per new fact (A-MEM-light).
pub const MAX_LINKS_PER_FACT: usize = 2;
/// Confidence multiplier applied to a superseded old entry.
pub const SUPERSEDED_CONFIDENCE_FACTOR: f32 = 0.5;
/// Max existing entries handed to the extractor as dedup context
/// (top related via FTS recall).
pub const MAX_DEDUP_CONTEXT: usize = 10;
/// Char cap for the rendered profile-preference prompt block.
pub const MAX_PROFILE_PROMPT_CHARS: usize = 2_000;
/// Default Hermes-style nudge interval: extract every Nth completed
/// turn (failure turns always extract; `0` = every turn).
pub const DEFAULT_PROFILE_NUDGE_INTERVAL: usize = 10;

/// Extract entity candidates from a fact text by pure heuristic
/// (no LLM call), precision-first for German text:
///
/// - quoted terms always count (explicitly marked by the author);
/// - multi-word capitalized sequences (2+ words) count as one phrase;
/// - a SINGLE token counts only with a strong shape: it contains a
///   digit (`Alpha-01`, `node18`), a hyphen (`well-known`), a
///   CamelCase transition (`DockerEngine`, `myApp`), or is an acronym
///   of ≥2 uppercase letters (`CPU`, `NASA`).
///
/// A lone capitalized word NEVER counts on its own: in German every
/// noun is capitalized (`Server`, `Docker`, `Host`), so single-word
/// capitalization carries almost no entity signal. Tradeoff, stated
/// honestly: genuine single-word proper names (`Docker` as a product
/// name mid-sentence) are now MISSED unless quoted or shaped as
/// above — a few lost entity tags are cheaper than tagging every
/// German noun in every fact (which flooded the entity space and
/// poisoned entity-boost recall with non-discriminating tags).
/// Lowercased, deduplicated, capped at [`MAX_ENTITIES_PER_FACT`].
#[must_use]
pub fn extract_entities(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |candidate: &str, out: &mut Vec<String>| {
        let cleaned: String = candidate
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
            .to_owned();
        if cleaned.len() < 2 {
            return;
        }
        let tag = cleaned.to_lowercase();
        if !out.iter().any(|e| e == &tag) && out.len() < MAX_ENTITIES_PER_FACT {
            out.push(tag);
        }
    };
    // Quoted terms first (explicitly marked by the author).
    let mut quoted = String::new();
    let mut in_quote = false;
    for c in text.chars() {
        if c == '"' || c == '\'' || c == '`' {
            if in_quote {
                push(&quoted, &mut out);
                quoted.clear();
            }
            in_quote = !in_quote;
        } else if in_quote {
            quoted.push(c);
        }
    }
    // Word runs: a capitalized run of ≥2 words is a phrase; a lone
    // word only counts with a strong token shape (see above).
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut i = 0usize;
    while i < words.len() {
        let word = words[i].trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
        let capitalized = word.chars().next().is_some_and(char::is_uppercase);
        if capitalized {
            // Extend the run while following words are capitalized.
            let mut j = i + 1;
            let mut phrase = word.to_owned();
            while j < words.len() {
                let next =
                    words[j].trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
                if next.chars().next().is_some_and(char::is_uppercase) {
                    phrase.push(' ');
                    phrase.push_str(next);
                    j += 1;
                } else {
                    break;
                }
            }
            if j > i + 1 {
                // Multi-word capitalized sequence: a name/phrase.
                push(&phrase, &mut out);
            } else if token_has_entity_shape(word) {
                push(word, &mut out);
            }
            i = j;
        } else {
            if token_has_entity_shape(word) {
                push(word, &mut out);
            }
            i += 1;
        }
    }
    out
}

/// Strong single-token entity shape (see [`extract_entities`]):
/// digit, hyphen, CamelCase transition, or ≥2-uppercase acronym.
fn token_has_entity_shape(word: &str) -> bool {
    if word.len() < 2 {
        return false;
    }
    if word.chars().any(|c| c.is_ascii_digit()) || word.contains('-') {
        return true;
    }
    // CamelCase: an uppercase letter following a lowercase letter
    // (`DockerEngine`, `myApp`).
    let mut prev_lower = false;
    for c in word.chars() {
        if c.is_uppercase() && prev_lower {
            return true;
        }
        prev_lower = c.is_lowercase();
    }
    // Acronym: at least two uppercase letters and no lowercase
    // letter at all (`CPU`, `NASA`, `A1` has only one -> no).
    let uppercase = word.chars().filter(|c| c.is_uppercase()).count();
    uppercase >= 2 && !word.chars().any(|c| c.is_lowercase())
}

/// Top related existing fact/preference texts for the dedup prompt:
/// FTS recall over the transcript keywords (top [`MAX_DEDUP_CONTEXT`],
/// newest-first fallback when FTS finds nothing).
#[must_use]
pub fn related_profile_context(store: &MemoryStore, transcript_tail: &str) -> Vec<String> {
    let query = transcript_keywords(transcript_tail);
    let query = if query.is_empty() {
        String::new()
    } else {
        query
    };
    let hits = store.recall(&query, MAX_DEDUP_CONTEXT).unwrap_or_default();
    let mut out: Vec<String> = hits
        .into_iter()
        .filter(|e| matches!(e.kind, MemoryKind::Fact | MemoryKind::Preference))
        .map(|e| e.text)
        .collect();
    if out.is_empty() {
        out = store
            .recall("", MAX_DEDUP_CONTEXT)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| matches!(e.kind, MemoryKind::Fact | MemoryKind::Preference))
            .map(|e| e.text)
            .collect();
    }
    out.truncate(MAX_DEDUP_CONTEXT);
    out
}

/// Crude keyword query from a transcript: alphanumeric tokens longer
/// than 3 chars, most frequent first (max 8), space-joined (FTS OR).
fn transcript_keywords(transcript_tail: &str) -> String {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for token in transcript_tail
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
    {
        if token.chars().count() > 3 {
            *counts.entry(token.to_owned()).or_insert(0) += 1;
        }
    }
    let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(8);
    ranked
        .iter()
        .map(|(t, _)| t.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Render stored profile preferences as a capped prompt block
/// (Letta-light: preference entries only, newest first,
/// [`MAX_PROFILE_PROMPT_CHARS`] cap; the agent injects it into the
/// transient dynamic user suffix, not the stable system prompt).
/// Empty → empty string.
/// Facts are deliberately NOT rendered here (they surface via
/// ordinary recall); only standing preferences shape every turn.
#[must_use]
pub fn render_profile_preferences(prefs: &[MemoryEntry]) -> String {
    let prefs: Vec<&MemoryEntry> = prefs
        .iter()
        .filter(|e| e.kind == MemoryKind::Preference)
        .collect();
    if prefs.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\n## User profile preferences\n");
    for pref in prefs {
        let line = format!("- {}\n", pref.text);
        if out.len() + line.len() > MAX_PROFILE_PROMPT_CHARS {
            break;
        }
        out.push_str(&line);
    }
    if out.len() > MAX_PROFILE_PROMPT_CHARS {
        out.truncate(MAX_PROFILE_PROMPT_CHARS);
    }
    out
}

/// One extracted profile fact: only `Fact`/`Preference` kinds.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileFact {
    /// `Fact` or `Preference` (other kinds are discarded at parse).
    pub kind: MemoryKind,
    /// Fact text (trimmed, capped at [`MAX_PROFILE_FACT_CHARS`] chars).
    pub text: String,
    /// Importance 1–10 (clamped).
    pub importance: i32,
}

/// Robust JSON-array parse of an extractor reply.
///
/// Tolerance: markdown code fences (```json … ```) are stripped;
/// broken entries are skipped individually; unknown kinds discarded;
/// empty texts discarded; text capped at [`MAX_PROFILE_FACT_CHARS`]
/// chars; at most [`MAX_PROFILE_FACTS_PER_TURN`] facts returned;
/// importance clamped to 1..=10 (missing → 5). Anything that is not
/// a JSON array yields an empty Vec (no panic, no fabricated facts).
#[must_use]
pub fn parse_profile_facts(raw: &str) -> Vec<ProfileFact> {
    let stripped = strip_code_fence(raw);
    let Some(array_start) = stripped.find('[') else {
        return Vec::new();
    };
    let Some(array_end) = stripped.rfind(']') else {
        return Vec::new();
    };
    if array_end <= array_start {
        return Vec::new();
    }
    let slice = &stripped[array_start..=array_end];
    let Ok(value) = serde_json::from_str::<serde_json::Value>(slice) else {
        return Vec::new();
    };
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    let mut out: Vec<ProfileFact> = Vec::new();
    for item in items {
        if out.len() >= MAX_PROFILE_FACTS_PER_TURN {
            break;
        }
        let Some(text_raw) = item.get("text").and_then(|v| v.as_str()) else {
            continue; // broken entry: skip individually
        };
        let text: String = text_raw
            .trim()
            .chars()
            .take(MAX_PROFILE_FACT_CHARS)
            .collect();
        if text.trim().is_empty() {
            continue;
        }
        let kind = match item.get("kind").and_then(|v| v.as_str()) {
            Some("fact") => MemoryKind::Fact,
            Some("preference") => MemoryKind::Preference,
            _ => continue, // unknown kinds discarded
        };
        let importance_raw = item.get("importance").and_then(|v| v.as_i64()).unwrap_or(5);
        let importance = i32::try_from(importance_raw).unwrap_or(5).clamp(1, 10);
        out.push(ProfileFact {
            kind,
            text,
            importance,
        });
    }
    out
}

/// Remove a surrounding markdown code fence if present.
fn strip_code_fence(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        // Drop the optional language tag on the first line.
        let body = match rest.find('\n') {
            Some(nl) => &rest[nl + 1..],
            None => rest,
        };
        return body.strip_suffix("```").unwrap_or(body).trim().to_owned();
    }
    trimmed.to_owned()
}

/// Transcript tail for the extractor prompt: last messages rendered
/// `[role] text` like the reflector, hard-capped at ~8000 chars.
#[must_use]
pub fn transcript_tail(history: &[Message]) -> String {
    let mut out = String::new();
    for message in history.iter().rev() {
        let role = match message.role {
            primecortex_types::Role::User => "user",
            primecortex_types::Role::Assistant => "assistant",
            primecortex_types::Role::System => "system",
            primecortex_types::Role::Tool => "tool",
        };
        let text: String = message.plain_text().chars().take(1_000).collect();
        if text.trim().is_empty() {
            continue;
        }
        let line = format!("[{role}] {text}\n");
        if out.len() + line.len() > 8_000 && !out.is_empty() {
            break;
        }
        out.push_str(&line);
        if out.len() >= 8_000 {
            break;
        }
    }
    // Reversed above (newest first); flip per-message lines back.
    let lines: Vec<&str> = out.lines().collect();
    let mut flipped = String::new();
    for line in lines.iter().rev() {
        flipped.push_str(line);
        flipped.push('\n');
    }
    flipped
}

/// One-shot profile extractor over a provider (same Collect pattern
/// as [`crate::reflect::Reflector`]: stream the request, join the
/// text deltas, parse). Provider errors yield an empty Vec.
pub struct ProfileExtractor {
    provider: Arc<dyn primecortex_provider::Provider>,
    /// Reasoning effort for extraction calls. Empty (the default) =
    /// provider default — deliberately NOT a hardcoded `max`, same
    /// Reviewer discipline as the reflector (see
    /// [`crate::reflect::Reflector`]).
    reasoning_effort: String,
}

impl ProfileExtractor {
    /// Build from a resolved provider (CLI: the Reviewer role — the
    /// SAME provider as the reflector, never a second one).
    #[must_use]
    pub fn new(provider: Arc<dyn primecortex_provider::Provider>) -> Self {
        Self {
            provider,
            reasoning_effort: String::new(),
        }
    }

    /// Set the reasoning effort sent on extraction calls (empty =
    /// provider default). Returns `self` for chaining.
    #[must_use]
    pub fn with_reasoning_effort(mut self, reasoning_effort: impl Into<String>) -> Self {
        self.reasoning_effort = reasoning_effort.into();
        self
    }

    /// Extract profile facts from a transcript tail (rendered text,
    /// capped by the caller or here) given existing fact texts for
    /// dedup. Never errors: any provider/parse failure → empty Vec.
    pub async fn extract(&self, transcript_tail: &str, existing: &[String]) -> Vec<ProfileFact> {
        let existing_block = if existing.is_empty() {
            "(none)".to_owned()
        } else {
            existing
                .iter()
                .take(MAX_EXISTING_PROFILE_FACTS)
                .map(|t| format!("- {t}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let req = primecortex_provider::CompletionRequest {
            system: "You extract durable profile facts from a conversation transcript (Mem0 / Generative Agents style). \
                     Extract ONLY explicitly stated, durable facts about the user, the project or the infrastructure \
                     (preferences, standing rules, hosts, stacks) as a JSON array \
                     [{\"kind\":\"fact|preference\",\"text\":\"...\",\"importance\":1-10}]. \
                     If nothing is worth saving, return an empty JSON array. \
                     Invent nothing, include no transient small talk, no secrets, no passwords or keys. \
                     Importance: critical rules/prohibitions 9-10, stable preferences 6-8, fleeting facts 1-4. \
                     Existing facts are listed to avoid duplicates. Output ONLY the JSON array; [] when nothing qualifies."
                .to_owned(),
            messages: vec![Message::user(format!(
                "Existing facts (do not repeat):\n{existing_block}\n\nTranscript:\n{transcript_tail}"
            ))],
            tools: Vec::new(),
            reasoning_effort: self.reasoning_effort.clone(),
            max_tokens: None,
            response_format: None,
        };
        let text = match self.provider.stream(req).await {
            Ok(mut stream) => {
                use futures::StreamExt as _;
                let mut acc = String::new();
                let mut failed = false;
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => acc.push_str(&t),
                        Ok(_) => {}
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if failed { String::new() } else { acc }
            }
            Err(_) => String::new(),
        };
        if text.trim().is_empty() {
            return Vec::new();
        }
        parse_profile_facts(&text)
    }

    /// Convenience over a message history: renders the transcript
    /// tail (last ~8000 chars) and extracts (see [`Self::extract`]).
    pub async fn extract_from_history(
        &self,
        history: &[Message],
        existing: &[String],
    ) -> Vec<ProfileFact> {
        let tail = transcript_tail(history);
        if tail.trim().is_empty() {
            return Vec::new();
        }
        self.extract(&tail, existing).await
    }
}

/// Persist profile facts into the memory store, best effort, ADD-only.
///
/// Dedup: a fact whose (kind, normalized text) already exists in the
/// store — or was already seen in this batch — is counted as
/// `skipped` and never re-upserted (the store's own dedup would merge
/// it, but skipping keeps the counts honest and avoids a useless
/// confidence boost per turn). New facts become
/// [`MemoryEntry::new`] with `importance = Some(clamped)`, tags
/// `["profile", "entity:<name>", …]` (entities from
/// [`extract_entities`]), confidence [`PROFILE_FACT_CONFIDENCE`].
/// Existing entries are NEVER overwritten or deleted.
///
/// Contradiction (ADD-only): when a new fact shares an `entity:` tag
/// with an existing entry and their texts contradict ([`primecortex_memory::texts_contradict`]),
/// the old entry is kept but tagged `superseded`, its confidence is
/// multiplied by [`SUPERSEDED_CONFIDENCE_FACTOR`], and the new entry
/// links `supersedes` → old. It is NOT deleted (no bi-temporal
/// validity interval exists in this schema — see module docs).
///
/// Links (A-MEM-light): each new fact gets at most
/// [`MAX_LINKS_PER_FACT`] `supports` edges to existing entries that
/// share an entity tag or have high token overlap; `contradicts`
/// neighbours are linked as `supersedes` instead and not counted
/// against the supports budget. Old texts are never evolved.
///
/// Store errors count as `skipped`, never panic.
///
/// Returns `(added, skipped)`.
#[must_use]
pub fn persist_profile_facts(store: &MemoryStore, facts: &[ProfileFact]) -> (usize, usize) {
    let mut added = 0usize;
    let mut skipped = 0usize;
    // Snapshot of fact/preference entries already in the store
    // (dedup keys + entity/link candidates). Never mutated by us
    // except superseded old rows (see below).
    let existing: Vec<MemoryEntry> = store
        .recall("", 100)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| matches!(e.kind, MemoryKind::Fact | MemoryKind::Preference))
        .collect();
    let existing_keys: HashSet<(String, String)> = existing
        .iter()
        .map(|e| {
            (
                kind_key(e.kind),
                primecortex_memory::normalize_text(&e.text),
            )
        })
        .filter(|(_, norm)| !norm.is_empty())
        .collect();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for fact in facts {
        let norm = primecortex_memory::normalize_text(&fact.text);
        let key = (kind_key(fact.kind), norm.clone());
        if norm.is_empty() || existing_keys.contains(&key) {
            skipped += 1;
            continue;
        }
        if !seen.insert(key) {
            skipped += 1;
            continue;
        }
        let entities = extract_entities(&fact.text);
        let mut entry = MemoryEntry::new(fact.kind, fact.text.clone());
        entry.importance = Some(fact.importance.clamp(1, 10));
        entry.tags = vec![PROFILE_TAG.to_owned()];
        for entity in &entities {
            entry.tags.push(format!("{ENTITY_TAG_PREFIX}{entity}"));
        }
        entry.confidence = PROFILE_FACT_CONFIDENCE;
        let Ok(row_id) = store.upsert(&entry) else {
            skipped += 1;
            continue;
        };
        added += 1;
        let entity_tags: HashSet<String> = entities
            .iter()
            .map(|e| format!("{ENTITY_TAG_PREFIX}{e}"))
            .collect();
        // Rank candidates: contradicting (shared entity) first, then
        // shared-entity / high-overlap supporters.
        let mut contradicting: Vec<&MemoryEntry> = Vec::new();
        let mut supporters: Vec<(usize, &MemoryEntry)> = Vec::new();
        for cand in &existing {
            let shares_entity = cand.tags.iter().any(|t| entity_tags.contains(t));
            if !shares_entity {
                continue;
            }
            if primecortex_memory::texts_contradict(&fact.text, &cand.text) {
                contradicting.push(cand);
            } else {
                let overlap = token_overlap(&fact.text, &cand.text);
                supporters.push((overlap, cand));
            }
        }
        supporters.sort_by_key(|a| std::cmp::Reverse(a.0));
        // Supersede contradicting olds (tag + decay, never delete).
        for old in &contradicting {
            let _ = store.add_relation(&row_id, RelationKind::Supersedes, &old.id.to_string(), 1.0);
            let mut faded = store
                .get(&old.id.to_string())
                .ok()
                .flatten()
                .unwrap_or_else(|| (*old).clone());
            if !faded.tags.iter().any(|t| t == SUPERSEDED_TAG) {
                faded.tags.push(SUPERSEDED_TAG.to_owned());
            }
            faded.confidence *= SUPERSEDED_CONFIDENCE_FACTOR;
            let _ = store.upsert(&faded);
        }
        // A-MEM-light supports links (budget-capped).
        for (_, cand) in supporters.iter().take(MAX_LINKS_PER_FACT) {
            let _ = store.add_relation(&row_id, RelationKind::Supports, &cand.id.to_string(), 0.7);
        }
    }
    (added, skipped)
}

/// Stable string key for a kind (dedup keys; `MemoryKind` has no `Hash`).
fn kind_key(kind: MemoryKind) -> String {
    match kind {
        MemoryKind::Fact => "fact".to_owned(),
        MemoryKind::Preference => "preference".to_owned(),
        MemoryKind::Lesson => "lesson".to_owned(),
        MemoryKind::Procedure => "procedure".to_owned(),
        MemoryKind::Insight => "insight".to_owned(),
    }
}

/// Shared normalized-token count between two texts (link heuristic).
fn token_overlap(a: &str, b: &str) -> usize {
    let norm = |s: &str| -> HashSet<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let ta = norm(a);
    let tb = norm(b);
    ta.iter().filter(|t| tb.contains(*t)).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_json_array_two_facts() {
        let raw = r#"[{"kind":"fact","text":"Host A betreibt Stack B","importance":7},{"kind":"preference","text":"Antworten auf Deutsch","importance":8}]"#;
        let facts = parse_profile_facts(raw);
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].kind, MemoryKind::Fact);
        assert_eq!(facts[0].text, "Host A betreibt Stack B");
        assert_eq!(facts[0].importance, 7);
        assert_eq!(facts[1].kind, MemoryKind::Preference);
        assert_eq!(facts[1].importance, 8);
    }

    #[test]
    fn parse_json_in_code_fence() {
        let raw = "```json\n[{\"kind\":\"fact\",\"text\":\"Host A betreibt Stack B\",\"importance\":5}]\n```";
        let facts = parse_profile_facts(raw);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].text, "Host A betreibt Stack B");
    }

    #[test]
    fn parse_broken_entry_is_skipped_individually() {
        // Middle entry has no text; the valid neighbours survive.
        let raw = r#"[{"kind":"fact","text":"Host A betreibt Stack B"},{"kind":"fact"},{"kind":"preference","text":"Kurz antworten"}]"#;
        let facts = parse_profile_facts(raw);
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].text, "Host A betreibt Stack B");
        assert_eq!(facts[1].text, "Kurz antworten");
        assert_eq!(facts[1].importance, 5, "missing importance defaults to 5");
    }

    #[test]
    fn parse_unknown_kind_and_empty_text_discarded() {
        let raw = r#"[{"kind":"lesson","text":"sollte verworfen werden"},{"kind":"fact","text":"  "},{"kind":"fact","text":"Host A betreibt Stack B"}]"#;
        let facts = parse_profile_facts(raw);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].text, "Host A betreibt Stack B");
    }

    #[test]
    fn parse_importance_clamped() {
        let raw = r#"[{"kind":"fact","text":"a","importance":0},{"kind":"fact","text":"b","importance":99}]"#;
        let facts = parse_profile_facts(raw);
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].importance, 1);
        assert_eq!(facts[1].importance, 10);
    }

    #[test]
    fn parse_empty_and_non_json_yield_empty() {
        assert!(parse_profile_facts("").is_empty());
        assert!(parse_profile_facts("   \n ").is_empty());
        assert!(parse_profile_facts("kein json hier").is_empty());
        assert!(parse_profile_facts("review the turn; repeat what worked.").is_empty());
        assert!(parse_profile_facts("[]").is_empty());
        assert!(parse_profile_facts("[{kaputt").is_empty());
    }

    #[test]
    fn parse_caps_count_at_eight() {
        let items: Vec<String> = (0..12)
            .map(|i| format!(r#"{{"kind":"fact","text":"fakt {i}"}}"#))
            .collect();
        let raw = format!("[{}]", items.join(","));
        let facts = parse_profile_facts(&raw);
        assert_eq!(facts.len(), MAX_PROFILE_FACTS_PER_TURN);
    }

    #[test]
    fn persist_dedupes_against_store_and_batch() {
        let store = MemoryStore::in_memory().expect("store");
        let facts = vec![
            ProfileFact {
                kind: MemoryKind::Fact,
                text: "Host A betreibt Stack B".to_owned(),
                importance: 7,
            },
            ProfileFact {
                kind: MemoryKind::Preference,
                text: "Antworten auf Deutsch".to_owned(),
                importance: 8,
            },
        ];
        let (added, skipped) = persist_profile_facts(&store, &facts);
        assert_eq!((added, skipped), (2, 0));
        assert_eq!(store.len().expect("len"), 2);
        // Same texts again (normalized-equal variants included):
        // all skipped, no new rows.
        let dupes = vec![
            ProfileFact {
                kind: MemoryKind::Fact,
                text: "host a betreibt stack b!".to_owned(),
                importance: 9,
            },
            ProfileFact {
                kind: MemoryKind::Preference,
                text: "Antworten auf Deutsch".to_owned(),
                importance: 8,
            },
        ];
        let (added2, skipped2) = persist_profile_facts(&store, &dupes);
        assert_eq!((added2, skipped2), (0, 2));
        assert_eq!(store.len().expect("len"), 2);
        // Stored shape: kind/text/importance/tags/confidence.
        let hits = store.recall("", 10).expect("recall");
        let fact = hits
            .iter()
            .find(|e| e.text == "Host A betreibt Stack B")
            .expect("fact stored");
        assert_eq!(fact.kind, MemoryKind::Fact);
        assert_eq!(fact.importance, Some(7));
        // tags: profile + heuristic entity tags (entity:stack b etc.).
        assert_eq!(fact.tags.first().map(String::as_str), Some("profile"));
        assert!(
            fact.tags.iter().any(|t| t.starts_with("entity:")),
            "entity tags expected: {:?}",
            fact.tags
        );
        assert!((fact.confidence - 0.7).abs() < 1e-6);
    }

    #[test]
    fn extract_entities_heuristic() {
        // Capitalized phrase + quoted term; sentence-initial lone
        // word dropped, mid-sentence capitals kept.
        let ents = extract_entities("Host A läuft auf \"Stack B\" stabil.");
        assert!(ents.contains(&"stack b".to_owned()), "{ents:?}");
        assert!(ents.contains(&"host a".to_owned()), "{ents:?}");
        // Pure lowercase text yields only quoted entities (if any).
        assert!(extract_entities("alles klein geschrieben").is_empty());
        // Cap respected.
        let many = extract_entities("Alpha Beta Gamma Delta Epsilon Zeta Eta Theta");
        assert!(many.len() <= MAX_ENTITIES_PER_FACT, "{many:?}");
    }

    #[test]
    fn extract_entities_german_nouns_are_not_entities() {
        // German nouns are capitalized by default: single capitalized
        // words (Server, Docker, Ich at sentence start) must NOT be
        // tagged as entities.
        let ents = extract_entities("Ich habe den Server neu gestartet und Docker geprüft.");
        assert!(
            !ents.iter().any(|e| e.contains("server")),
            "no server entity from a plain German noun: {ents:?}"
        );
        assert!(
            !ents.iter().any(|e| e.contains("docker")),
            "no docker entity from a plain German noun: {ents:?}"
        );
        assert!(
            ents.is_empty(),
            "no strong shapes in that sentence: {ents:?}"
        );
        // Strong shapes DO count: digit/hyphen token, acronym,
        // CamelCase, and multi-word capitalized phrases.
        let strong =
            extract_entities("Alpha-01 hängt, die CPU von DockerEngine läuft auf Stack B.");
        assert!(strong.contains(&"alpha-01".to_owned()), "{strong:?}");
        assert!(strong.contains(&"cpu".to_owned()), "{strong:?}");
        assert!(strong.contains(&"dockerengine".to_owned()), "{strong:?}");
        assert!(strong.contains(&"stack b".to_owned()), "{strong:?}");
        // Lowercase-start tokens with a strong shape count too.
        let lower = extract_entities("node18 und myApp laufen");
        assert!(lower.contains(&"node18".to_owned()), "{lower:?}");
        assert!(lower.contains(&"myapp".to_owned()), "{lower:?}");
    }

    #[test]
    fn persist_supersedes_contradicting_fact_add_only() {
        let store = MemoryStore::in_memory().expect("store");
        // Old fact about the same entity (tag seeded by persist 1).
        let (a, _) = persist_profile_facts(
            &store,
            &[ProfileFact {
                kind: MemoryKind::Fact,
                text: "Host A betreibt immer Stack B".to_owned(),
                importance: 6,
            }],
        );
        assert_eq!(a, 1);
        let old = store
            .recall("", 5)
            .expect("recall")
            .into_iter()
            .next()
            .expect("old row");
        let old_id = old.id.to_string();
        let old_conf = old.confidence;
        assert!(
            old.tags.iter().any(|t| t.starts_with("entity:")),
            "old row carries entity tags: {:?}",
            old.tags
        );
        // New fact contradicts (negation + shared content + shared
        // entity): old row must survive, tagged superseded, conf halved.
        let (a2, _) = persist_profile_facts(
            &store,
            &[ProfileFact {
                kind: MemoryKind::Fact,
                text: "Host A betreibt niemals Stack B".to_owned(),
                importance: 9,
            }],
        );
        assert_eq!(a2, 1, "new contradicting fact added (ADD-only)");
        assert_eq!(store.len().expect("len"), 2, "old row NOT deleted");
        let faded = store.get(&old_id).expect("get").expect("old row kept");
        assert!(
            faded.tags.iter().any(|t| t == SUPERSEDED_TAG),
            "old row tagged superseded: {:?}",
            faded.tags
        );
        assert!(
            (faded.confidence - old_conf * SUPERSEDED_CONFIDENCE_FACTOR).abs() < 1e-6,
            "old confidence halved: {} vs {old_conf}",
            faded.confidence
        );
        // Supersedes edge from the new row to the old row exists.
        let new_row = store
            .recall("", 5)
            .expect("recall")
            .into_iter()
            .find(|e| e.id.to_string() != old_id)
            .expect("new row");
        let edges = store.relations_of(&new_row.id.to_string()).expect("edges");
        assert!(
            edges
                .iter()
                .any(|r| r.relation == RelationKind::Supersedes && r.target_id == old_id),
            "supersedes edge expected: {edges:?}"
        );
    }

    #[test]
    fn persist_links_supporting_fact_via_shared_entity() {
        let store = MemoryStore::in_memory().expect("store");
        let _ = persist_profile_facts(
            &store,
            &[ProfileFact {
                kind: MemoryKind::Fact,
                text: "Host A betreibt Stack B stabil".to_owned(),
                importance: 6,
            }],
        );
        let first = store
            .recall("", 5)
            .expect("recall")
            .into_iter()
            .next()
            .expect("first row");
        let (a, _) = persist_profile_facts(
            &store,
            &[ProfileFact {
                kind: MemoryKind::Fact,
                text: "Host A nutzt Stack B täglich".to_owned(),
                importance: 6,
            }],
        );
        assert_eq!(a, 1);
        let second = store
            .recall("", 5)
            .expect("recall2")
            .into_iter()
            .find(|e| e.id != first.id)
            .expect("second row");
        let edges = store.relations_of(&second.id.to_string()).expect("edges");
        assert!(
            edges.iter().any(
                |r| r.relation == RelationKind::Supports && r.target_id == first.id.to_string()
            ),
            "supports link via shared entity expected: {edges:?}"
        );
        assert!(edges.len() <= MAX_LINKS_PER_FACT, "link budget: {edges:?}");
    }

    #[test]
    fn render_profile_preferences_caps_and_filters() {
        let mut pref = MemoryEntry::new(MemoryKind::Preference, "Antworten auf Deutsch");
        pref.tags = vec!["profile".to_owned()];
        let fact = MemoryEntry::new(MemoryKind::Fact, "Host A betreibt Stack B");
        let rendered = render_profile_preferences(&[fact, pref.clone()]);
        assert!(rendered.contains("User profile preferences"), "{rendered}");
        assert!(rendered.contains("Deutsch"), "{rendered}");
        assert!(
            !rendered.contains("Host A betreibt"),
            "facts are not rendered: {rendered}"
        );
        assert!(render_profile_preferences(&[]).is_empty());
        pref.text = "x".repeat(MAX_PROFILE_PROMPT_CHARS * 2);
        let big = render_profile_preferences(&[pref]);
        assert!(big.len() <= MAX_PROFILE_PROMPT_CHARS, "cap: {}", big.len());
    }
}
