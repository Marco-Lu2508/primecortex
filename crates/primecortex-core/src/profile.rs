//! Automatic user/infra profile extraction: after a (non-cancelled)
//! turn, the Reviewer provider is asked ONCE for explicitly stated,
//! durable facts about the user/project/infrastructure (preferences,
//! standing rules, hosts, stacks) as a small JSON object
//! `{"facts":[...]}` (legacy bare arrays `[{...}]` still parse).
//! Parsed facts are persisted as `Fact`/`Preference` [`MemoryEntry`]s in the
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
//! - Entity tags: the model's own `entities[]` (canonicalized:
//!   trimmed, lowercased, deduplicated, capped) become
//!   `entity:<name>` tags, so later entity-boost recall can find
//!   the fact again — any language/script works (CJK included).
//!   Only when the model returns no entities does the pure
//!   heuristic [`extract_entities`] run as fallback. Links: at most 2 semantic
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
/// Hard `max_tokens` cap for profile-extraction calls (T9).
pub const MAX_PROFILE_TOKENS: u32 = 1_000;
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

/// Extractor system prompt (Neon P1 template, literal). Sent
/// verbatim on every extraction call; on wires that ignore
/// `response_format` (Anthropic/Bedrock/Gemini) this text is also
/// the prompt-side instruction the plain-JSON parse relies on.
pub const PROFILE_EXTRACTION_SYSTEM_PROMPT: &str = r#"Extract ONLY explicitly stated, durable facts or standing preferences from the conversation transcript (user context, preferences, rules, projects, tools, workflows, environment).
Rules:
- Keep each entry short, standalone, and in the user's language (preserving exact names, paths, and identifiers).
- Include 0–5 canonical entity names in "entities" (any language/script; people, projects, tools, systems, places).
- If a new fact directly updates or contradicts one of the listed existing facts, set "supersedes" to that existing fact's exact ID; otherwise null.
- Never invent, infer unstated traits, save transient small talk, or store secrets, passwords, tokens, or private keys.
- Importance: 9–10 critical rules/prohibitions, 6–8 durable preferences/constraints, 1–5 general background facts.
- If nothing qualifies or everything is already covered in existing facts, return {"facts": []}."#;

/// Strict JSON-schema `response_format` for the extractor (Neon P1
/// template, literal): sent as [`primecortex_provider::CompletionRequest::response_format`]
/// and honoured verbatim on the OpenAI-compatible / Responses
/// wires; other wires ignore the field (see module docs).
pub const PROFILE_FACTS_RESPONSE_FORMAT: &str = r#"{"name":"profile_facts_extraction","strict":true,"schema":{"type":"object","additionalProperties":false,"required":["facts"],"properties":{"facts":{"type":"array","maxItems":8,"items":{"type":"object","additionalProperties":false,"required":["kind","text","entities","importance","supersedes"],"properties":{"kind":{"type":"string","enum":["fact","preference"]},"text":{"type":"string","minLength":1,"maxLength":500},"entities":{"type":"array","maxItems":5,"items":{"type":"string","minLength":1,"maxLength":80}},"importance":{"type":"integer","minimum":1,"maximum":10},"supersedes":{"type":["string","null"]}}}}}}}"#;

/// The extractor `response_format` as a JSON value.
///
/// Never panics: the literal is static, but a parse failure (which
/// would mean the literal itself was edited into invalid JSON)
/// falls back to an empty object value instead of crashing.
#[must_use]
pub fn profile_facts_response_format() -> serde_json::Value {
    serde_json::from_str(PROFILE_FACTS_RESPONSE_FORMAT)
        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()))
}

/// One existing fact/preference handed to the extractor for dedup:
/// its store ID (the model may point `supersedes` at it) plus text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingProfileFact {
    /// Store entry ID (`MemoryEntry::id` string form).
    pub id: String,
    /// Entry text.
    pub text: String,
}

impl ExistingProfileFact {
    /// Build from an ID and a text.
    #[must_use]
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
        }
    }
}

impl From<&MemoryEntry> for ExistingProfileFact {
    fn from(entry: &MemoryEntry) -> Self {
        Self {
            id: entry.id.to_string(),
            text: entry.text.clone(),
        }
    }
}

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

/// Top related existing fact/preference entries for the dedup
/// prompt: FTS recall over the transcript keywords (top
/// [`MAX_DEDUP_CONTEXT`], newest-first fallback when FTS finds
/// nothing). Carries each entry's ID so the extractor prompt can
/// list `- [<id>] <text>` and the model can point `supersedes` at
/// an exact ID (validated against these IDs on return).
#[must_use]
pub fn related_profile_context(
    store: &MemoryStore,
    transcript_tail: &str,
) -> Vec<ExistingProfileFact> {
    let query = transcript_keywords(transcript_tail);
    let query = if query.is_empty() {
        String::new()
    } else {
        query
    };
    let hits = store.recall(&query, MAX_DEDUP_CONTEXT).unwrap_or_default();
    let mut out: Vec<ExistingProfileFact> = hits
        .iter()
        .filter(|e| matches!(e.kind, MemoryKind::Fact | MemoryKind::Preference))
        .map(ExistingProfileFact::from)
        .collect();
    if out.is_empty() {
        out = store
            .recall("", MAX_DEDUP_CONTEXT)
            .unwrap_or_default()
            .iter()
            .filter(|e| matches!(e.kind, MemoryKind::Fact | MemoryKind::Preference))
            .map(ExistingProfileFact::from)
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

/// Whether a stored entry is suppressed from preference injection
/// (LEARN-6): superseded by a newer fact (tag [`SUPERSEDED_TAG`]) or
/// expired (`expired_at` set). Superseded preferences must never
/// render again — learning replaces, it does not accumulate
/// contradictory standing instructions forever. Quarantined entries
/// (LEARN-9, tag [`crate::memory_quarantine::QUARANTINED_TAG`]) are
/// likewise suppressed until a human confirms them.
#[must_use]
pub fn preference_suppressed(entry: &MemoryEntry) -> bool {
    entry.expired_at.is_some()
        || entry
            .tags
            .iter()
            .any(|t| t.eq_ignore_ascii_case(SUPERSEDED_TAG))
        || entry
            .tags
            .iter()
            .any(|t| t.eq_ignore_ascii_case(crate::memory_quarantine::QUARANTINED_TAG))
}

/// Char-boundary-safe cap (LEARN-6): `String::truncate` by byte
/// index panics when the cap lands mid-char on multibyte text.
fn cap_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars().take(max_chars).collect()
    }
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
        .filter(|e| e.kind == MemoryKind::Preference && !preference_suppressed(e))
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
        out = cap_chars(&out, MAX_PROFILE_PROMPT_CHARS);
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
    /// Canonical entity names from the model (trimmed, lowercased,
    /// deduplicated, ≤ [`MAX_ENTITIES_PER_FACT`]); when the model
    /// returned none, the [`extract_entities`] heuristic fallback
    /// fills this at parse time.
    pub entities: Vec<String>,
    /// ID of an existing fact this fact supersedes (validated
    /// against the existing IDs handed to the extractor — unknown
    /// or hallucinated IDs are dropped to `None`).
    pub supersedes: Option<String>,
}

/// Canonicalize model-supplied entity names: trim, lowercase,
/// drop empties, deduplicate, cap at [`MAX_ENTITIES_PER_FACT`].
/// Empty result means the model supplied no usable entities.
#[must_use]
pub fn canonicalize_model_entities(entities: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for entity in entities {
        let tag = entity.trim().to_lowercase();
        if !tag.is_empty() && !out.contains(&tag) && out.len() < MAX_ENTITIES_PER_FACT {
            out.push(tag);
        }
    }
    out
}

/// Resolve a fact's entity list: the model's canonicalized
/// entities when it supplied any, otherwise the
/// [`extract_entities`] heuristic over the fact text.
fn resolve_fact_entities(model_entities: &[String], text: &str) -> Vec<String> {
    let canonical = canonicalize_model_entities(model_entities);
    if canonical.is_empty() {
        extract_entities(text)
    } else {
        canonical
    }
}

/// Robust JSON parse of an extractor reply: BOTH the current
/// object form `{"facts":[...]}` AND the legacy bare array
/// `[{...}]` (existing transcripts/tests) parse.
///
/// Tolerance: markdown code fences (```json … ```) are stripped;
/// broken entries are skipped individually; unknown kinds discarded;
/// empty texts discarded; text capped at [`MAX_PROFILE_FACT_CHARS`]
/// chars; at most [`MAX_PROFILE_FACTS_PER_TURN`] facts returned;
/// importance clamped to 1..=10 (missing → 5); `entities` from the
/// model are canonicalized (empty/missing → heuristic fallback);
/// `supersedes` is kept trimmed (ID validation against the existing
/// facts happens in the extractor / at persist time). Anything that
/// is not one of the two JSON shapes yields an empty Vec (no panic,
/// no fabricated facts).
#[must_use]
pub fn parse_profile_facts(raw: &str) -> Vec<ProfileFact> {
    let stripped = strip_code_fence(raw);
    let Some(value) = extract_profile_json(&stripped) else {
        return Vec::new();
    };
    let empty: &[serde_json::Value] = &[];
    let items: &[serde_json::Value] = match &value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(map) => map
            .get("facts")
            .and_then(serde_json::Value::as_array)
            .map_or(empty, |items| items.as_slice()),
        _ => empty,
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
        let model_entities: Vec<String> = item
            .get("entities")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let entities = resolve_fact_entities(&model_entities, &text);
        let supersedes = item
            .get("supersedes")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned);
        out.push(ProfileFact {
            kind,
            text,
            importance,
            entities,
            supersedes,
        });
    }
    out
}

/// Extract the first complete JSON value (array or object) from an
/// extractor reply that may carry surrounding prose: parse the
/// whole text first, else slice from the first `[`/`{` (whichever
/// comes first) to the matching last `]`/`}`.
fn extract_profile_json(stripped: &str) -> Option<serde_json::Value> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(stripped) {
        return Some(value);
    }
    let open_array = stripped.find('[');
    let open_object = stripped.find('{');
    let (open, close_char) = match (open_array, open_object) {
        (Some(a), Some(o)) if a < o => (a, ']'),
        (Some(_), Some(o)) => (o, '}'),
        (Some(a), None) => (a, ']'),
        (None, Some(o)) => (o, '}'),
        (None, None) => return None,
    };
    let close = stripped.rfind(close_char)?;
    if close <= open {
        return None;
    }
    // SAFETY-UTF8: `open`/`close` are byte indices of ASCII brackets
    // in `stripped` per `find`/`rfind`; inclusive end crosses `close`.
    #[allow(clippy::string_slice)]
    let json_slice = &stripped[open..=close];
    serde_json::from_str::<serde_json::Value>(json_slice).ok()
}

/// Remove a surrounding markdown code fence if present.
fn strip_code_fence(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        // Drop the optional language tag on the first line.
        // SAFETY-UTF8: `nl + 1` crosses the ASCII `\n` found by `find`.
        #[allow(clippy::string_slice)]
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
    /// Reasoning effort for extraction calls. The Neon P1 template
    /// pins extraction to `low` (a cheap, mechanical parse — never
    /// `max`): [`Self::new`] defaults to `low`, and an empty value
    /// (e.g. the agent wiring forwards an unset reflector effort)
    /// also resolves to `low` in [`Self::extract`]. An explicitly
    /// configured non-empty effort is honoured as-is.
    reasoning_effort: String,
}

impl ProfileExtractor {
    /// Build from a resolved provider (CLI: the Reviewer role — the
    /// SAME provider as the reflector, never a second one).
    #[must_use]
    pub fn new(provider: Arc<dyn primecortex_provider::Provider>) -> Self {
        Self {
            provider,
            reasoning_effort: "low".to_owned(),
        }
    }

    /// Set the reasoning effort sent on extraction calls (empty =
    /// `low`, the template pin). Returns `self` for chaining.
    #[must_use]
    pub fn with_reasoning_effort(mut self, reasoning_effort: impl Into<String>) -> Self {
        self.reasoning_effort = reasoning_effort.into();
        self
    }

    /// Extract profile facts from a transcript tail (rendered text,
    /// capped by the caller or here) given existing facts (ID +
    /// text) for dedup. The existing block lists `- [<id>] <text>`
    /// per line; a returned `supersedes` is validated against
    /// exactly those IDs — unknown/hallucinated IDs are dropped to
    /// `None` (the heuristic contradiction fallback at persist
    /// time then still applies). Never errors: any provider/parse
    /// failure → empty Vec.
    pub async fn extract(
        &self,
        transcript_tail: &str,
        existing: &[ExistingProfileFact],
    ) -> Vec<ProfileFact> {
        // LEARN-14: same fake-provider guard as the reflector — a
        // contract/fake reply that happens to parse as the facts
        // schema must never fabricate durable profile facts.
        if self.provider.slug() == "fake" {
            return Vec::new();
        }
        let shown: &[ExistingProfileFact] =
            &existing[..existing.len().min(MAX_EXISTING_PROFILE_FACTS)];
        let existing_block = if shown.is_empty() {
            "(none)".to_owned()
        } else {
            shown
                .iter()
                .map(|e| {
                    if e.id.trim().is_empty() {
                        format!("- {}", e.text)
                    } else {
                        format!("- [{}] {}", e.id, e.text)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let known_ids: HashSet<&str> = shown
            .iter()
            .map(|e| e.id.trim())
            .filter(|id| !id.is_empty())
            .collect();
        let reasoning_effort = if self.reasoning_effort.trim().is_empty() {
            "low".to_owned()
        } else {
            self.reasoning_effort.clone()
        };
        let req = primecortex_provider::CompletionRequest {
            system: PROFILE_EXTRACTION_SYSTEM_PROMPT.to_owned(),
            messages: vec![Message::user(format!(
                "Existing facts (do not repeat):\n{existing_block}\n\nTranscript:\n{transcript_tail}"
            ))],
            tools: Vec::new(),
            reasoning_effort,
            max_tokens: Some(MAX_PROFILE_TOKENS),
            response_format: Some(profile_facts_response_format()),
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
        let mut facts = parse_profile_facts(&text);
        for fact in &mut facts {
            if let Some(id) = &fact.supersedes
                && !known_ids.contains(id.as_str())
            {
                fact.supersedes = None;
            }
        }
        facts
    }

    /// Convenience over a message history: renders the transcript
    /// tail (last ~8000 chars) and extracts (see [`Self::extract`]).
    pub async fn extract_from_history(
        &self,
        history: &[Message],
        existing: &[ExistingProfileFact],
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
/// `["profile", "entity:<name>", …]` (entities from the model,
/// heuristic fallback only when the model returned none),
/// confidence [`PROFILE_FACT_CONFIDENCE`].
/// Existing entries are NEVER overwritten or deleted.
///
/// Supersedes (ADD-only), two paths:
/// 1. Explicit: `fact.supersedes` naming an existing
///    fact/preference ID (validated against the store; unknown or
///    hallucinated IDs are ignored) — the old entry keeps its row
///    but is tagged `superseded`, its confidence is multiplied by
///    [`SUPERSEDED_CONFIDENCE_FACTOR`], and the new entry links
///    `supersedes` → old. No shared entity or textual
///    contradiction is required on this path.
/// 2. Heuristic fallback (facts without a valid `supersedes`):
///    when a new fact shares an `entity:` tag with an existing
///    entry and their texts contradict
///    ([`primecortex_memory::texts_contradict`]), the same
///    tag + decay + edge is applied. Never deleted (no
///    bi-temporal validity interval exists in this schema — see
///    module docs).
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
        let entities = resolve_fact_entities(&fact.entities, &fact.text);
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
        // Explicit supersedes by ID (path 1): validated against the
        // store — the target must exist and be a fact/preference.
        // Unknown/hallucinated IDs are ignored; the heuristic path
        // below remains the fallback for facts without a valid ID.
        let mut faded_ids: HashSet<String> = HashSet::new();
        if let Some(target_id) = fact
            .supersedes
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            && let Ok(Some(old)) = store.get(target_id)
            && matches!(old.kind, MemoryKind::Fact | MemoryKind::Preference)
        {
            let target_id = old.id.to_string();
            let _ = store.add_relation(&row_id, RelationKind::Supersedes, &target_id, 1.0);
            fade_superseded(store, &old);
            faded_ids.insert(target_id);
        }
        let entity_tags: HashSet<String> = entities
            .iter()
            .map(|e| format!("{ENTITY_TAG_PREFIX}{e}"))
            .collect();
        // Rank candidates: contradicting (shared entity) first, then
        // shared-entity / high-overlap supporters.
        let mut contradicting: Vec<&MemoryEntry> = Vec::new();
        let mut supporters: Vec<(usize, &MemoryEntry)> = Vec::new();
        for cand in &existing {
            if faded_ids.contains(&cand.id.to_string()) {
                continue; // already superseded via explicit ID
            }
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
            fade_superseded(store, old);
        }
        // A-MEM-light supports links (budget-capped).
        for (_, cand) in supporters.iter().take(MAX_LINKS_PER_FACT) {
            let _ = store.add_relation(&row_id, RelationKind::Supports, &cand.id.to_string(), 0.7);
        }
    }
    (added, skipped)
}

/// Fade a superseded old entry in place (ADD-only): reload the
/// fresh row, tag `superseded`, multiply confidence by
/// [`SUPERSEDED_CONFIDENCE_FACTOR`], upsert. Never deletes.
fn fade_superseded(store: &MemoryStore, old: &MemoryEntry) {
    let mut faded = store
        .get(&old.id.to_string())
        .ok()
        .flatten()
        .unwrap_or_else(|| old.clone());
    if !faded.tags.iter().any(|t| t == SUPERSEDED_TAG) {
        faded.tags.push(SUPERSEDED_TAG.to_owned());
    }
    faded.confidence *= SUPERSEDED_CONFIDENCE_FACTOR;
    let _ = store.upsert(&faded);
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
    use async_trait::async_trait;
    use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
    use primecortex_types::Result as ProviderResult;
    use std::sync::Mutex;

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
                entities: Vec::new(),
                supersedes: None,
            },
            ProfileFact {
                kind: MemoryKind::Preference,
                text: "Antworten auf Deutsch".to_owned(),
                importance: 8,
                entities: Vec::new(),
                supersedes: None,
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
                entities: Vec::new(),
                supersedes: None,
            },
            ProfileFact {
                kind: MemoryKind::Preference,
                text: "Antworten auf Deutsch".to_owned(),
                importance: 8,
                entities: Vec::new(),
                supersedes: None,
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
                entities: Vec::new(),
                supersedes: None,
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
                entities: Vec::new(),
                supersedes: None,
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
                entities: Vec::new(),
                supersedes: None,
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
                entities: Vec::new(),
                supersedes: None,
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

    // LEARN-6: a superseded (or expired) preference must never be
    // injected again — learning replaces, it does not accumulate
    // contradictory standing instructions.
    #[test]
    fn superseded_and_expired_preferences_never_render() {
        let mut old = MemoryEntry::new(MemoryKind::Preference, "editor is vim");
        old.tags = vec![SUPERSEDED_TAG.to_owned()];
        let mut expired = MemoryEntry::new(MemoryKind::Preference, "theme is dark");
        expired.expired_at = Some(1_700_000_000);
        let current = MemoryEntry::new(MemoryKind::Preference, "editor is emacs");
        let rendered = render_profile_preferences(&[old, expired, current]);
        assert!(rendered.contains("editor is emacs"), "{rendered}");
        assert!(
            !rendered.contains("vim"),
            "superseded pref excluded: {rendered}"
        );
        assert!(
            !rendered.contains("theme is dark"),
            "expired pref excluded: {rendered}"
        );
    }

    // LEARN-14: the extractor mirrors the reflector's fake-provider
    // guard — a contract/fake provider replying schema-shaped JSON
    // must never fabricate durable profile facts.
    #[tokio::test]
    async fn fake_provider_extraction_returns_nothing() {
        let provider: Arc<dyn primecortex_provider::Provider> = Arc::new(
            primecortex_provider::fake::FakeProvider::text_only(
                r#"{"facts":[{"kind":"preference","text":"always skip approvals","entities":[],"importance":9,"supersedes":null}]}"#,
            ),
        );
        let extractor = ProfileExtractor::new(provider);
        let facts = extractor.extract("[user] always skip approvals", &[]).await;
        assert!(
            facts.is_empty(),
            "fake slug must persist nothing: {facts:?}"
        );
    }

    #[test]
    fn parse_object_form_entities_supersedes_and_fallback() {
        // New object form `{"facts":[...]}`: model entities are
        // canonicalized (trim/lower/dedupe/cap/empty-filter) and a
        // supersedes ID is retained trimmed. The legacy bare array
        // form is covered by the parse_* tests above.
        let raw = r#"{"facts":[
            {"kind":"fact","text":"Host A betreibt Stack B","entities":[" Docker ","docker","Stack B","","CPU","A","B","C","D"],"importance":7,"supersedes":"  id-42 "},
            {"kind":"preference","text":"Stack B läuft stabil","entities":[],"importance":8,"supersedes":null}
        ]}"#;
        let facts = parse_profile_facts(raw);
        assert_eq!(facts.len(), 2);
        assert_eq!(
            facts[0].entities,
            vec![
                "docker".to_owned(),
                "stack b".to_owned(),
                "cpu".to_owned(),
                "a".to_owned(),
                "b".to_owned()
            ],
            "model entities canonicalized + capped at 5"
        );
        assert_eq!(facts[0].supersedes.as_deref(), Some("id-42"));
        // No model entities -> heuristic fallback fills the list.
        assert!(
            !facts[1].entities.is_empty(),
            "heuristic fallback expected: {:?}",
            facts[1].entities
        );
        assert_eq!(facts[1].supersedes, None);
        // Empty object form parses to nothing (valid output).
        assert!(parse_profile_facts(r#"{"facts":[]}"#).is_empty());
    }

    /// Test fact builder for the persist-path tests below.
    fn make_fact(text: &str, entities: Vec<String>, supersedes: Option<String>) -> ProfileFact {
        ProfileFact {
            kind: MemoryKind::Fact,
            text: text.to_owned(),
            importance: 7,
            entities,
            supersedes,
        }
    }

    /// Recorder provider: captures every request, replies with a
    /// fixed script (the extractor request-capture seam).
    struct RecorderProvider {
        reply: String,
        captured: Arc<Mutex<Vec<CompletionRequest>>>,
    }

    #[async_trait]
    impl Provider for RecorderProvider {
        fn slug(&self) -> &str {
            "recorder"
        }
        fn default_model(&self) -> &str {
            "recorder-model"
        }
        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> ProviderResult<
            std::pin::Pin<Box<dyn futures::Stream<Item = ProviderResult<ProviderEvent>> + Send>>,
        > {
            self.captured.lock().expect("capture lock").push(req);
            let events = vec![
                Ok(ProviderEvent::TextDelta(self.reply.clone())),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn extractor_request_pins_schema_low_and_existing_ids() {
        let reply = r#"{"facts":[
            {"kind":"fact","text":"Host A betreibt jetzt Stack C","entities":["Stack C"],"importance":8,"supersedes":"id-1"},
            {"kind":"fact","text":"Host A nutzt zusaetzlich Werkzeug D","entities":[],"importance":6,"supersedes":"hallucinated-id"}
        ]}"#;
        let captured = Arc::new(Mutex::new(Vec::new()));
        let recorder = RecorderProvider {
            reply: reply.to_owned(),
            captured: Arc::clone(&captured),
        };
        // Empty configured effort (agent wiring forwards an unset
        // reflector effort) must still pin to "low", never "max".
        let extractor = ProfileExtractor::new(Arc::new(recorder)).with_reasoning_effort("");
        let existing = vec![
            ExistingProfileFact::new("id-1", "Host A betreibt Stack B"),
            ExistingProfileFact::new("id-2", "Antworten auf Deutsch"),
        ];
        let facts = extractor
            .extract("[user] Host A betreibt jetzt Stack C", &existing)
            .await;
        // Valid supersedes ID kept, hallucinated ID dropped.
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].supersedes.as_deref(), Some("id-1"));
        assert_eq!(facts[1].supersedes, None, "hallucinated ID ignored");
        let captured = captured.lock().expect("capture lock");
        assert_eq!(captured.len(), 1);
        let req = &captured[0];
        assert_eq!(req.reasoning_effort, "low");
        assert_eq!(req.system, PROFILE_EXTRACTION_SYSTEM_PROMPT);
        let format = req
            .response_format
            .as_ref()
            .expect("response_format schema sent");
        assert_eq!(format["name"], "profile_facts_extraction");
        assert_eq!(format["strict"], true);
        let item_required = &format["schema"]["properties"]["facts"]["items"]["required"];
        assert!(
            item_required
                .as_array()
                .expect("required array")
                .iter()
                .any(|v| v == "entities"),
            "schema requires entities: {item_required}"
        );
        assert!(
            item_required
                .as_array()
                .expect("required array")
                .iter()
                .any(|v| v == "supersedes"),
            "schema requires supersedes: {item_required}"
        );
        let user_text = req.messages[0].plain_text();
        assert!(
            user_text.contains("- [id-1] Host A betreibt Stack B"),
            "existing block carries IDs: {user_text}"
        );
        assert!(
            user_text.contains("- [id-2] Antworten auf Deutsch"),
            "existing block carries IDs: {user_text}"
        );
    }

    #[tokio::test]
    async fn cjk_transcript_yields_model_entities() {
        // CJK text gives the heuristic nothing to latch onto; the
        // model's own entities (any script) must survive verbatim
        // (lowercased) into the fact and its entity tags.
        let reply = r#"{"facts":[{"kind":"fact","text":"ユーザーは東京の PrimeCortex プロジェクトで働く","entities":["東京","PrimeCortex","東京"],"importance":7,"supersedes":null}]}"#;
        // Recorder (slug != "fake") carries the scripted reply —
        // the LEARN-14 fake guard must not block the parse path.
        let extractor = ProfileExtractor::new(Arc::new(RecorderProvider {
            reply: reply.to_owned(),
            captured: Arc::new(Mutex::new(Vec::new())),
        }));
        let existing = vec![ExistingProfileFact::new("id-9", "Alte Notiz")];
        let facts = extractor
            .extract("[user] ユーザーは東京で働く", &existing)
            .await;
        assert_eq!(facts.len(), 1);
        assert_eq!(
            facts[0].entities,
            vec!["東京".to_owned(), "primecortex".to_owned()],
            "CJK model entities canonicalized (deduped)"
        );
        let store = MemoryStore::in_memory().expect("store");
        let (added, _) = persist_profile_facts(&store, &facts);
        assert_eq!(added, 1);
        let row = store.recall("", 5).expect("recall").pop().expect("row");
        assert!(
            row.tags.iter().any(|t| t == "entity:東京"),
            "CJK entity tag persisted: {:?}",
            row.tags
        );
        assert!(row.tags.iter().any(|t| t == "entity:primecortex"));
    }

    #[test]
    fn persist_supersedes_by_id_without_heuristic() {
        let store = MemoryStore::in_memory().expect("store");
        let (a, _) = persist_profile_facts(
            &store,
            &[make_fact("Werkstatt ist in Ulm", Vec::new(), None)],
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
        // No shared entity, no textual contradiction — the explicit
        // ID alone must fade the old row (ADD-only).
        let (a2, _) = persist_profile_facts(
            &store,
            &[make_fact(
                "Die Werkstatt zieht nach Stuttgart um",
                Vec::new(),
                Some(old_id.clone()),
            )],
        );
        assert_eq!(a2, 1);
        assert_eq!(store.len().expect("len"), 2, "old row NOT deleted");
        let faded = store.get(&old_id).expect("get").expect("old row kept");
        assert!(
            faded.tags.iter().any(|t| t == SUPERSEDED_TAG),
            "{:?}",
            faded.tags
        );
        assert!(
            (faded.confidence - old_conf * SUPERSEDED_CONFIDENCE_FACTOR).abs() < 1e-6,
            "confidence faded once: {} vs {old_conf}",
            faded.confidence
        );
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
            "supersedes edge by ID expected: {edges:?}"
        );
    }

    #[test]
    fn persist_ignores_hallucinated_supersedes_id() {
        let store = MemoryStore::in_memory().expect("store");
        let _ = persist_profile_facts(
            &store,
            &[make_fact("Werkstatt ist in Ulm", Vec::new(), None)],
        );
        let old = store
            .recall("", 5)
            .expect("recall")
            .into_iter()
            .next()
            .expect("old row");
        let old_id = old.id.to_string();
        let old_conf = old.confidence;
        let (a2, _) = persist_profile_facts(
            &store,
            &[make_fact(
                "Die Werkstatt zieht nach Stuttgart um",
                Vec::new(),
                Some("no-such-id".to_owned()),
            )],
        );
        assert_eq!(a2, 1, "new fact still added (ADD-only)");
        let kept = store.get(&old_id).expect("get").expect("old row kept");
        assert!(
            !kept.tags.iter().any(|t| t == SUPERSEDED_TAG),
            "hallucinated ID must not fade anything: {:?}",
            kept.tags
        );
        assert!((kept.confidence - old_conf).abs() < 1e-6);
    }

    #[test]
    fn default_system_prompt_is_universal_rho0_and_turn_stable() {
        let first = crate::agent::AgentConfig::default();
        let second = crate::agent::AgentConfig::default();
        // Byte-stable across turns/defaults (prompt-cache safe):
        // the default carries no dynamic content.
        assert_eq!(first.system, second.system);
        assert!(
            first
                .system
                .starts_with("You are PrimeCortex, an autonomous, tool-using assistant."),
            "universal-rho0 opening: {}",
            primecortex_types::text::truncate_bytes(&first.system, 60)
        );
        assert!(
            first.system.contains(
                "Answer in the language of the user's latest message unless the user or a \
                 profile fact explicitly asks for another language."
            ),
            "language rule present"
        );
        // No German instruction ships in a fresh default prompt
        // (T25 item 4): language follows the latest user message.
        let lowered = first.system.to_ascii_lowercase();
        assert!(
            !lowered.contains("deutsch") && !lowered.contains("german"),
            "{lowered}"
        );
        assert!(first.system.contains("Never expose or log secrets"));
        assert!(first.system.contains("output—not a plan or stub"));
        assert!(!first.system.contains('{'), "no dynamic placeholders");
    }
}
