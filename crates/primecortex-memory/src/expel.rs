//! ExpeL-style experience pool + insight operations (arXiv:2308.10144).
//!
//! - **Experience pool**: successful/failed trajectory pairs stored as
//!   ordinary memory entries tagged `expel:success` / `expel:failure`
//!   (plus `expel:<task>`), so the existing FTS/graph machinery serves
//!   retrieval unchanged.
//! - **Insights**: cross-trajectory lessons stored as
//!   `kind = insight` entries with an importance count. Operations:
//!   `ADD` (new insight, count starts at 2), `EDIT` (rewrite text,
//!   count unchanged), `UPVOTE` (+1), `DOWNVOTE` (−1; at 0 the insight
//!   is deleted). Counts persist in the `insight_count` column.
//! - **Extraction**: comparing a success/failure pair for the same
//!   task yields one insight. With a provider, the model drafts it
//!   (honestly labelled); without one, a deterministic heuristic
//!   template names the differing moves. The insight always enters
//!   at count 2 and must still earn its keep via recall ranking.

use primecortex_types::{MemoryEntry, MemoryKind, PrimeCortexError, Result};
use std::sync::Arc;

/// Starting importance count for a fresh insight (ExpeL default).
pub const INSIGHT_START_COUNT: i32 = 2;
/// Tag prefix for successful pool trajectories.
pub const POOL_SUCCESS_TAG: &str = "expel:success";
/// Tag prefix for failed pool trajectories.
pub const POOL_FAILURE_TAG: &str = "expel:failure";
/// Tag prefix for state-signature repo ids (`sig-repo-<repo>`).
pub const SIG_REPO_PREFIX: &str = "sig-repo-";
/// Tag prefix for state-signature touched paths (`sig-path-<slug>`).
pub const SIG_PATH_PREFIX: &str = "sig-path-";
/// Tag prefix for state-signature error data (`sig-err-…`).
pub const SIG_ERR_PREFIX: &str = "sig-err-";
/// Tag prefix for the normalized error class (`sig-err-class-<class>`).
pub const SIG_ERR_CLASS_PREFIX: &str = "sig-err-class-";

/// Structured state signature of one episode (Opus-5.5 point 4.2):
/// the situation a trajectory ran in, persisted as `sig-…` tags on
/// the ExpeL pool entry so later retrieval can key on *state*
/// (repo, touched paths, error class/strings) instead of only on
/// the task slug.
///
/// Honest scope: without an embedder every match here is an exact
/// tag/token heuristic — repo/path/class tags must match literally
/// (after the normalizations below) and text matches count shared
/// content tokens. There is no semantic similarity; differently
/// worded *paths* or repos do not match. The slug tag
/// (`expel:<task>`) stays as a fallback/pairing key, but state
/// retrieval never requires slug equality.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StateSignature {
    /// Normalized repo id: cwd basename, lowercased, non-alphanumerics
    /// collapsed to `-` (see [`normalize_repo_id`]); `"unknown"` when
    /// the cwd has no usable basename.
    pub repo_id: String,
    /// Paths touched/read this episode, relative to the cwd where
    /// possible (see [`normalize_touched_path`]), deduplicated.
    pub touched_paths: Vec<String>,
    /// Normalized error class. Precedence (see
    /// [`error_class_from_parts`]): `loop_guard`, else the concrete
    /// class classified from the first tool error (e.g. `not_found`,
    /// `permission_denied`, `timeout`, `parse_error`, `denied`,
    /// `cancelled`, `already_exists`, fallback `tool_error`), else
    /// `correction` (user correction opened the turn), else `none`.
    pub error_class: String,
    /// Normalized error strings (first line, paths/numbers masked,
    /// see [`normalize_error_string`]); empty on an error-free turn.
    pub normalized_errors: Vec<String>,
}

impl StateSignature {
    /// The `sig-…` tags this signature persists as. An empty/default
    /// signature yields no tags, so legacy `pool_add` entries stay
    /// byte-identical to before. Path and error tags are slugified
    /// (lowercase, non-alphanumerics to `-`, capped) — matching is
    /// therefore exact on the *normalized* forms, by design.
    #[must_use]
    pub fn tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = Vec::new();
        let repo = signature_tag_slug(&self.repo_id);
        if !repo.is_empty() {
            tags.push(format!("{SIG_REPO_PREFIX}{repo}"));
        }
        let mut paths_seen = 0usize;
        for path in &self.touched_paths {
            if paths_seen >= 8 {
                break;
            }
            let normalized = normalize_touched_path(path, "");
            let slug = signature_tag_slug(&normalized);
            if slug.is_empty() {
                continue;
            }
            let tag = format!("{SIG_PATH_PREFIX}{slug}");
            if !tags.contains(&tag) {
                tags.push(tag);
                paths_seen += 1;
            }
        }
        if !self.error_class.is_empty() && self.error_class != "none" {
            let slug = signature_tag_slug(&self.error_class);
            if !slug.is_empty() {
                tags.push(format!("{SIG_ERR_CLASS_PREFIX}{slug}"));
            }
        }
        for error in &self.normalized_errors {
            let slug = signature_tag_slug(error);
            if !slug.is_empty() {
                let tag = format!("{SIG_ERR_PREFIX}{slug}");
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
        }
        tags
    }
}

/// Lowercase slug for signature tags: alphanumerics kept, every
/// other run collapsed to one `-`, capped at 80 chars.
fn signature_tag_slug(text: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(ch.to_ascii_lowercase());
            if out.chars().count() >= 80 {
                break;
            }
        } else {
            pending_dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

/// Normalized repo id for a cwd: its basename, slugified
/// (`/home/x/My_Repo/` → `my-repo`); `"unknown"` when there is no
/// usable basename (root, empty). Basename-only by design: two
/// checkouts of different repos that share a basename collide —
/// that is the documented heuristic limit, not a stable identity.
#[must_use]
pub fn normalize_repo_id(cwd: &str) -> String {
    let base = std::path::Path::new(cwd.trim())
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let slug = signature_tag_slug(&base);
    if slug.is_empty() {
        "unknown".to_owned()
    } else {
        slug
    }
}

/// Normalize one candidate touched path relative to `cwd`:
/// backslashes to `/`, a `cwd/` prefix stripped, a leading `./`
/// stripped. Returns `""` for anything that is not path-like
/// (URLs, strings with spaces, overlong tokens, or a bare word
/// without `/` whose extension is not a known file extension) —
/// callers treat `""` as "no path here". Heuristic by design.
#[must_use]
pub fn normalize_touched_path(raw: &str, cwd: &str) -> String {
    let trimmed = raw.trim().trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}'
        )
    });
    if trimmed.is_empty() || trimmed.len() > 240 || trimmed.contains(' ') || trimmed.contains("://")
    {
        return String::new();
    }
    let mut path = trimmed.replace('\\', "/");
    let cwd_norm = cwd.trim().trim_end_matches('/').replace('\\', "/");
    if !cwd_norm.is_empty() {
        if path == cwd_norm {
            return String::new();
        }
        if let Some(rest) = path.strip_prefix(&format!("{cwd_norm}/")) {
            path = rest.to_owned();
        }
    }
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_owned();
    }
    let path = path.trim_matches('/').to_owned();
    if path.is_empty() {
        return String::new();
    }
    let last = path.rsplit('/').next().unwrap_or_default();
    let ext = last.rsplit('.').next().unwrap_or_default();
    let known_ext = matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "toml"
            | "md"
            | "json"
            | "txt"
            | "py"
            | "sh"
            | "yaml"
            | "yml"
            | "lock"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "go"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "java"
            | "csv"
            | "html"
            | "css"
            | "sql"
    ) && last.contains('.');
    if !path.contains('/') && !known_ext {
        return String::new();
    }
    path
}

/// Normalize an error string for signature storage/matching: first
/// non-empty line, lowercased, whitespace collapsed, path-like
/// tokens replaced by `<path>` and every digit run by `<n>`
/// (`"ENOENT crates/x.rs:42 missing"` → `"enoent <path> missing"`),
/// capped at 160 chars. Two wordings of the same failure therefore
/// share most of their normalized form even when file/line differ.
#[must_use]
pub fn normalize_error_string(raw: &str) -> String {
    let first = raw
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    let mut tokens: Vec<String> = Vec::new();
    for token in first.split_whitespace() {
        if token.contains('/') || token.contains('\\') {
            tokens.push("<path>".to_owned());
            continue;
        }
        let lowered = token.to_lowercase();
        let mut masked = String::new();
        let mut in_digits = false;
        for ch in lowered.chars() {
            if ch.is_ascii_digit() {
                if !in_digits {
                    masked.push_str("<n>");
                    in_digits = true;
                }
            } else {
                in_digits = false;
                masked.push(ch);
            }
        }
        let masked = masked.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '"' | '\''));
        if !masked.is_empty() {
            tokens.push(masked.to_owned());
        }
    }
    let joined = tokens.join(" ");
    joined.chars().take(160).collect()
}

/// Classify an error string into a coarse, stable error class by
/// keyword heuristic over its first non-empty line: `loop_guard`,
/// `not_found`, `permission_denied`, `timeout`, `parse_error`,
/// `cancelled`, `denied`, `already_exists`, else `tool_error`.
/// This is the "tool_error_kind" of the design note, refined from
/// the raw wording — deliberately small and explicit; unusual
/// wordings fall back to `tool_error` (still retrievable by class
/// + normalized-token overlap, never silently dropped).
#[must_use]
pub fn classify_error_string(raw: &str) -> String {
    let line = raw
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| line.contains(n));
    if has(&["[loop-guard]", "loop-guard", "loop guard"]) {
        "loop_guard".to_owned()
    } else if has(&[
        "no such file",
        "not found",
        "does not exist",
        "enoent",
        "missing file",
        "cannot find",
        "no such",
    ]) {
        "not_found".to_owned()
    } else if has(&[
        "permission denied",
        "access denied",
        "forbidden",
        "eperm",
        "eacces",
        "not permitted",
    ]) {
        "permission_denied".to_owned()
    } else if has(&["timed out", "timeout", "deadline exceeded"]) {
        "timeout".to_owned()
    } else if has(&[
        "malformed",
        "invalid json",
        "parse error",
        "parsing failed",
        "syntax error",
        "unexpected token",
    ]) {
        "parse_error".to_owned()
    } else if has(&["cancelled", "canceled"]) {
        "cancelled".to_owned()
    } else if has(&["already exists", "already in use", "eexist"]) {
        "already_exists".to_owned()
    } else if has(&["denied", "not approved", "blocked"]) {
        "denied".to_owned()
    } else {
        "tool_error".to_owned()
    }
}

/// Error class for an episode from its turn signals plus the raw
/// tool errors seen (the memory crate cannot see the core crate's
/// `TurnSignal`, so the agent passes the three booleans in).
/// Precedence: `loop_guard` > class of the first error >
/// `tool_error` (errors flagged but none captured) > `correction`
/// > `none`.
#[must_use]
pub fn error_class_from_parts(
    tool_errors: bool,
    loop_guard_stopped: bool,
    user_correction: bool,
    raw_errors: &[String],
) -> String {
    if loop_guard_stopped {
        "loop_guard".to_owned()
    } else if let Some(first) = raw_errors.first() {
        classify_error_string(first)
    } else if tool_errors {
        "tool_error".to_owned()
    } else if user_correction {
        "correction".to_owned()
    } else {
        "none".to_owned()
    }
}

/// Content tokens for the (heuristic) token-overlap terms: lowercase
/// alphanumeric runs of length ≥ 4 minus a small stopword list,
/// deduplicated in first-seen order.
fn signature_content_tokens(text: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "the", "and", "for", "with", "this", "that", "from", "into", "have", "was", "were", "are",
        "error", "failed", "failure",
    ];
    let mut out: Vec<String> = Vec::new();
    for token in text.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
        if token.chars().count() < 4 || STOPWORDS.contains(&token) {
            continue;
        }
        if !out.iter().any(|t| t == token) {
            out.push(token.to_owned());
        }
    }
    out
}

/// Shared token-overlap count (capped) between two texts.
fn token_overlap_capped(a_tokens: &[String], b_text: &str, cap: usize) -> usize {
    let b = signature_content_tokens(b_text);
    a_tokens.iter().filter(|t| b.contains(t)).count().min(cap)
}

/// The repo tag carried by an entry, if any (`sig-repo-<slug>`).
fn entry_repo_tag(tags: &[String]) -> Option<String> {
    tags.iter()
        .find(|t| t.to_lowercase().starts_with(SIG_REPO_PREFIX))
        .map(|t| t.to_lowercase())
}

/// Whether an entry carries any `sig-…` tag (legacy entries don't).
fn entry_has_signature(tags: &[String]) -> bool {
    tags.iter().any(|t| t.to_lowercase().starts_with("sig-"))
}

/// Candidate pool for state retrieval: entries carrying any wanted
/// signature tag (via the additive store helper) merged with pool
/// entries whose *text* matches `text_query` (FTS, pool-visible
/// because the query filters by the pool tags). Deduplicated by id.
fn state_candidates(
    store: &crate::store::MemoryStore,
    wanted_tags: &[String],
    text_query: &str,
) -> Vec<MemoryEntry> {
    let mut by_id: std::collections::HashMap<String, MemoryEntry> =
        std::collections::HashMap::new();
    if !wanted_tags.is_empty()
        && let Ok(hits) = store.entries_with_any_tag(wanted_tags, 200)
    {
        for entry in hits {
            by_id.insert(entry.id.to_string(), entry);
        }
    }
    if !text_query.trim().is_empty() {
        let mut query = crate::rank::RecallQuery::at(text_query, chrono::Utc::now().timestamp());
        query.tags = vec![POOL_SUCCESS_TAG.to_owned(), POOL_FAILURE_TAG.to_owned()];
        if let Ok(hits) = store.recall_scored(&query, 20) {
            for hit in hits {
                by_id.entry(hit.entry.id.to_string()).or_insert(hit.entry);
            }
        }
    }
    by_id.into_values().collect()
}

/// Sort state hits by (score desc, last_used desc, id asc) and cut.
fn finish_state_hits(mut scored: Vec<(f32, MemoryEntry)>, limit: usize) -> Vec<MemoryEntry> {
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.last_used_at.cmp(&a.1.last_used_at))
            .then_with(|| a.1.id.to_string().cmp(&b.1.id.to_string()))
    });
    scored
        .into_iter()
        .take(limit.clamp(1, 10))
        .map(|(_, e)| e)
        .collect()
}

/// Turn-start state retrieval: prior pool episodes (and signature-
/// tagged insights) in a similar state — same repo (hard filter
/// when the entry carries a different `sig-repo-` tag and the
/// query repo is known), overlapping touched paths, overlapping
/// task-text tokens. The task slug is deliberately *not* a
/// criterion: an episode pooled under a completely different slug
/// still matches here. Legacy entries without signature tags can
/// only surface on ≥2 shared text tokens. Heuristic scoring
/// (+3 repo, +2/shared path capped +6, +1/shared token capped +5);
/// no embedder involved.
#[must_use]
pub fn retrieve_at_start(
    store: &crate::store::MemoryStore,
    task_text: &str,
    query: &StateSignature,
    limit: usize,
) -> Vec<MemoryEntry> {
    let repo_tag = if query.repo_id.is_empty() {
        None
    } else {
        Some(format!(
            "{SIG_REPO_PREFIX}{}",
            signature_tag_slug(&query.repo_id)
        ))
    };
    let query_path_tags: Vec<String> = query
        .touched_paths
        .iter()
        .map(|p| normalize_touched_path(p, ""))
        .filter(|p| !p.is_empty())
        .map(|p| format!("{SIG_PATH_PREFIX}{}", signature_tag_slug(&p)))
        .collect();
    let mut wanted: Vec<String> = Vec::new();
    if let Some(tag) = &repo_tag {
        wanted.push(tag.clone());
    }
    for tag in &query_path_tags {
        if !wanted.contains(tag) {
            wanted.push(tag.clone());
        }
    }
    let task_tokens = signature_content_tokens(task_text);
    let mut scored: Vec<(f32, MemoryEntry)> = Vec::new();
    for entry in state_candidates(store, &wanted, task_text) {
        let entry_repo = entry_repo_tag(&entry.tags);
        if let (Some(want), Some(have)) = (&repo_tag, &entry_repo)
            && want != have
        {
            continue; // different repo context never matches
        }
        let mut score = 0f32;
        if let (Some(want), Some(have)) = (&repo_tag, &entry_repo)
            && want == have
        {
            score += 3.0;
        }
        let shared_paths = entry
            .tags
            .iter()
            .filter(|t| {
                let low = t.to_lowercase();
                low.starts_with(SIG_PATH_PREFIX) && query_path_tags.contains(&low)
            })
            .count();
        score += (2 * shared_paths).min(6) as f32;
        let shared_tokens = token_overlap_capped(&task_tokens, &entry.text, 5);
        score += shared_tokens as f32;
        if entry_has_signature(&entry.tags) {
            // Repo match alone is too weak to inject on (every prior
            // episode in this repo would ride into every turn): a
            // shared touched path or at least one shared task token
            // must corroborate the repo hit.
            if shared_paths == 0 && shared_tokens == 0 {
                continue;
            }
        } else if shared_tokens < 2 {
            continue; // legacy entries need real text evidence
        }
        scored.push((score, entry));
    }
    finish_state_hits(scored, limit)
}

/// On-error state retrieval, run at the first tool error of a turn:
/// pool episodes whose normalized error *class* matches the fresh
/// error (same class, different wording/file/line still matches),
/// subject to the same repo hard filter as
/// [`retrieve_at_start`], plus path/token overlap as tie-breakers.
/// Legacy entries without an error-class tag can surface on ≥2
/// shared normalized-error tokens. Heuristic only (class keywords
/// + exact tags/tokens); no embedder involved.
#[must_use]
pub fn retrieve_on_error(
    store: &crate::store::MemoryStore,
    raw_error: &str,
    query: &StateSignature,
    limit: usize,
) -> Vec<MemoryEntry> {
    let class = classify_error_string(raw_error);
    let normalized = normalize_error_string(raw_error);
    let error_tokens = signature_content_tokens(&normalized);
    let class_tag = format!("{SIG_ERR_CLASS_PREFIX}{}", signature_tag_slug(&class));
    let repo_tag = if query.repo_id.is_empty() {
        None
    } else {
        Some(format!(
            "{SIG_REPO_PREFIX}{}",
            signature_tag_slug(&query.repo_id)
        ))
    };
    let query_path_tags: Vec<String> = query
        .touched_paths
        .iter()
        .map(|p| normalize_touched_path(p, ""))
        .filter(|p| !p.is_empty())
        .map(|p| format!("{SIG_PATH_PREFIX}{}", signature_tag_slug(&p)))
        .collect();
    let mut wanted = vec![class_tag.clone()];
    if let Some(tag) = &repo_tag {
        wanted.push(tag.clone());
    }
    for tag in &query_path_tags {
        if !wanted.contains(tag) {
            wanted.push(tag.clone());
        }
    }
    let mut scored: Vec<(f32, MemoryEntry)> = Vec::new();
    for entry in state_candidates(store, &wanted, &normalized) {
        let entry_repo = entry_repo_tag(&entry.tags);
        if let (Some(want), Some(have)) = (&repo_tag, &entry_repo)
            && want != have
        {
            continue; // different repo context never matches
        }
        let class_match = entry.tags.iter().any(|t| t.to_lowercase() == class_tag);
        let mut score = 0f32;
        if class_match {
            score += 5.0;
        }
        if let (Some(want), Some(have)) = (&repo_tag, &entry_repo)
            && want == have
        {
            score += 2.0;
        }
        let shared_paths = entry
            .tags
            .iter()
            .filter(|t| {
                let low = t.to_lowercase();
                low.starts_with(SIG_PATH_PREFIX) && query_path_tags.contains(&low)
            })
            .count();
        score += (2 * shared_paths).min(6) as f32;
        // Token evidence: normalized-error tokens against the entry's
        // `sig-err-…` tag slugs plus its text.
        let err_tag_text = entry
            .tags
            .iter()
            .filter(|t| {
                let low = t.to_lowercase();
                low.starts_with(SIG_ERR_PREFIX) && !low.starts_with(SIG_ERR_CLASS_PREFIX)
            })
            .map(|t| {
                t.to_lowercase()
                    .trim_start_matches(SIG_ERR_PREFIX)
                    .replace('-', " ")
            })
            .collect::<Vec<_>>()
            .join(" ");
        let token_hits = token_overlap_capped(&error_tokens, &err_tag_text, 5)
            + token_overlap_capped(&error_tokens, &entry.text, 5);
        let token_hits = token_hits.min(5);
        score += token_hits as f32;
        if !class_match && token_hits < 2 {
            continue; // error retrieval needs error evidence
        }
        scored.push((score, entry));
    }
    finish_state_hits(scored, limit)
}

/// One insight operation (ExpeL insight extraction vocabulary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsightOp {
    /// Add a new insight (count starts at [`INSIGHT_START_COUNT`]).
    Add {
        /// Insight text.
        text: String,
    },
    /// Rewrite an existing insight's text (count unchanged).
    Edit {
        /// New text.
        text: String,
    },
    /// Increment the importance count.
    Upvote,
    /// Decrement; deletes the insight when the count reaches 0.
    Downvote,
}

/// Apply one insight operation to `store` for insight `id`
/// (`Add` ignores `id` and returns the new id).
///
/// Returns the surviving insight id, or `None` when a `Downvote`
/// deleted the entry. Errors: unknown id → `NotFound`; operating on
/// a non-insight entry → `InvalidInput`.
pub fn apply_insight_op(
    store: &crate::store::MemoryStore,
    id: Option<&str>,
    op: InsightOp,
) -> Result<Option<String>> {
    match op {
        InsightOp::Add { text } => {
            let mut entry = MemoryEntry::new(MemoryKind::Insight, text);
            entry.insight_count = Some(INSIGHT_START_COUNT);
            entry.importance = Some(7);
            let new_id = store.upsert(&entry)?;
            Ok(Some(new_id))
        }
        InsightOp::Edit { text } => {
            let id = require_insight_id(id)?;
            let mut entry = load_insight(store, id)?;
            entry.text = text;
            entry.last_used_at = chrono::Utc::now().timestamp();
            let kept = store.upsert(&entry)?;
            Ok(Some(kept))
        }
        InsightOp::Upvote => {
            let id = require_insight_id(id)?;
            let mut entry = load_insight(store, id)?;
            entry.insight_count = Some(entry.insight_count.unwrap_or(INSIGHT_START_COUNT) + 1);
            entry.last_used_at = chrono::Utc::now().timestamp();
            let kept = store.upsert(&entry)?;
            Ok(Some(kept))
        }
        InsightOp::Downvote => {
            let id = require_insight_id(id)?;
            let entry = load_insight(store, id)?;
            let next = entry.insight_count.unwrap_or(INSIGHT_START_COUNT) - 1;
            if next <= 0 {
                store.delete(id)?;
                return Ok(None);
            }
            let mut entry = entry;
            entry.insight_count = Some(next);
            entry.last_used_at = chrono::Utc::now().timestamp();
            let kept = store.upsert(&entry)?;
            Ok(Some(kept))
        }
    }
}

fn require_insight_id(id: Option<&str>) -> Result<&str> {
    id.ok_or_else(|| {
        PrimeCortexError::InvalidInput("insight operation requires an insight id".to_owned())
    })
}

fn load_insight(store: &crate::store::MemoryStore, id: &str) -> Result<MemoryEntry> {
    let entry = store
        .get(id)?
        .ok_or_else(|| PrimeCortexError::NotFound(format!("memory entry not found: {id}")))?;
    if entry.kind != MemoryKind::Insight {
        return Err(PrimeCortexError::InvalidInput(format!(
            "memory entry {id} is kind={:?}, not insight",
            entry.kind
        )));
    }
    Ok(entry)
}

/// Record one trajectory in the experience pool. `success` selects the
/// tag; `task` scopes pairs (`expel:<task>`). Returns the entry id.
/// Exactly [`pool_add_with_signature`] with an empty signature — the
/// `expel:success`/`expel:failure` + `expel:<task>` tags and nothing
/// else, so pre-existing callers keep their pool semantics verbatim.
pub fn pool_add(
    store: &crate::store::MemoryStore,
    task: &str,
    summary: impl Into<String>,
    success: bool,
) -> Result<String> {
    pool_add_with_signature(store, task, summary, success, &StateSignature::default())
}

/// [`pool_add`] plus the episode's [`StateSignature`] persisted as
/// additional `sig-repo-…` / `sig-path-…` / `sig-err-…` tags. The
/// `expel:success`/`expel:failure` and `expel:<task>` tags stay in
/// front and unchanged (pool visibility, pair extraction and the
/// slug fallback keep working exactly as before).
pub fn pool_add_with_signature(
    store: &crate::store::MemoryStore,
    task: &str,
    summary: impl Into<String>,
    success: bool,
    signature: &StateSignature,
) -> Result<String> {
    let mut entry = MemoryEntry::new(
        if success {
            MemoryKind::Procedure
        } else {
            MemoryKind::Lesson
        },
        summary,
    );
    entry.tags = vec![
        if success {
            POOL_SUCCESS_TAG.to_owned()
        } else {
            POOL_FAILURE_TAG.to_owned()
        },
        format!("expel:{task}"),
    ];
    for tag in signature.tags() {
        if !entry.tags.contains(&tag) {
            entry.tags.push(tag);
        }
    }
    entry.importance = Some(if success { 5 } else { 8 });
    let id = store.upsert(&entry)?;
    // LEARN-13 pool retention: oldest pool entries evict past
    // the cap in the same call that grows the pool.
    store.enforce_pool_cap(crate::store::retention::MAX_POOL_ENTRIES)?;
    Ok(id)
}

/// Extract one insight from a success/failure pair for `task`.
///
/// - With `provider`: the model compares both summaries and drafts
///   the lesson (empty/failure → heuristic template).
/// - Without: deterministic template naming the success move.
///
/// Wave 4 template gate: the deterministic template text must pass
/// `check_lesson_specificity` or the insight `Add` is skipped and an
/// [`PrimeCortexError::InvalidInput`] naming the verdict reason is
/// returned — template paths never create injectable content
/// (provider-drafted text is not gated here; pair distillation for
/// injectable lessons lives in `primecortex-core`).
///
/// The insight is stored via [`apply_insight_op`] `Add` (count 2)
/// and its id returned. Pair entries are linked `supports` from the
/// insight to the success (graph recall can surface them together).
pub async fn extract_insight_from_pair(
    store: &crate::store::MemoryStore,
    task: &str,
    success_summary: &str,
    failure_summary: &str,
    provider: Option<&Arc<dyn primecortex_provider::Provider>>,
) -> Result<String> {
    let drafted = match provider {
        Some(provider) => {
            let req = primecortex_provider::CompletionRequest {
                system: "You extract reusable insights (ExpeL style) by comparing a successful \
                         and a failed attempt at the same task. Output ONE short lesson \
                         (max 2 sentences) naming what the success did differently."
                    .to_owned(),
                messages: vec![primecortex_types::Message::user(format!(
                    "Task: {task}\nSuccess: {success_summary}\nFailure: {failure_summary}"
                ))],
                tools: Vec::new(),
                reasoning_effort: String::new(), // provider default (never hardcode max)
                max_tokens: None,
                response_format: None,
            };
            match provider.stream(req).await {
                Ok(mut stream) => {
                    use futures::StreamExt as _;
                    let mut text = String::new();
                    while let Some(event) = stream.next().await {
                        match event {
                            Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => {
                                text.push_str(&t);
                            }
                            Ok(_) => {}
                            Err(_) => {
                                text.clear();
                                break;
                            }
                        }
                    }
                    text.trim().to_owned()
                }
                Err(_) => String::new(),
            }
        }
        None => String::new(),
    };
    let (text, is_template) = if drafted.is_empty() {
        (
            format!(
                "Insight for {task}: the successful run ({success_summary}) differed from the \
             failed run ({failure_summary}); prefer the successful move and avoid the \
             failed one."
            ),
            true,
        )
    } else {
        (drafted.chars().take(500).collect::<String>(), false)
    };
    if is_template {
        let verdict = crate::lessons::check_lesson_specificity(&text, "", None);
        if !verdict.passed {
            eprintln!(
                "primecortex: DEBUG expel template insight skipped for {task} \
                 (specificity: {})",
                verdict.reason
            );
            return Err(PrimeCortexError::InvalidInput(format!(
                "template insight refused: specificity check failed ({})",
                verdict.reason
            )));
        }
    }
    let success_id = pool_add(store, task, success_summary.to_owned(), true)?;
    let _failure_id = pool_add(store, task, failure_summary.to_owned(), false)?;
    let insight_id = apply_insight_op(store, None, InsightOp::Add { text })?
        .ok_or_else(|| PrimeCortexError::Storage("insight add returned no id".to_owned()))?;
    // Graph link: insight supports the success entry (recall bonus).
    let _ = store.add_relation(
        &insight_id,
        crate::graph::RelationKind::Supports,
        &success_id,
        0.8,
    );
    Ok(insight_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;

    #[tokio::test]
    async fn pair_yields_insight_at_count_two() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        // Wave 4 template gate: summaries carry a concrete path token
        // so the template text passes specificity (bare "fixed the
        // race" prose is now refused, see the refusal test below).
        let id = extract_insight_from_pair(
            &store,
            "fix-flaky",
            "reproduced 20x in crates/foo/race.rs then fixed the race",
            "patched blindly without reproducing in crates/foo/race.rs",
            None,
        )
        .await
        .expect("insight");
        let entry = store.get(&id).expect("get").expect("row");
        assert_eq!(entry.kind, MemoryKind::Insight);
        assert_eq!(entry.insight_count, Some(2));
        assert!(entry.text.contains("fix-flaky"), "{}", entry.text);
    }

    #[tokio::test]
    async fn template_insight_refused_when_specificity_fails() {
        // Wave 4 item 3c: mechanism-free summaries make the template
        // text fail specificity — the Add is skipped (no insight row)
        // and the refusal names the verdict reason.
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let err = extract_insight_from_pair(
            &store,
            "fix-flaky",
            "reproduced then fixed the race",
            "patched blindly",
            None,
        )
        .await
        .expect_err("template insight must be refused");
        assert!(
            err.to_string().contains("no_concrete_mechanism_tokens"),
            "refusal names the reason: {err}"
        );
        let q = crate::rank::RecallQuery::at("", chrono::Utc::now().timestamp());
        let insights: Vec<_> = store
            .recall_scored(&q, 10)
            .expect("recall")
            .into_iter()
            .filter(|h| h.entry.kind == MemoryKind::Insight)
            .collect();
        assert!(insights.is_empty(), "no insight stored: {insights:?}");
    }

    #[tokio::test]
    async fn provider_drafted_insight_uses_model_text() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let provider: Arc<dyn primecortex_provider::Provider> = Arc::new(FakeProvider::text_only(
            "Always reproduce races before patching.",
        ));
        let id = extract_insight_from_pair(
            &store,
            "flaky-tests",
            "reproduced and isolated",
            "guessed a fix",
            Some(&provider),
        )
        .await
        .expect("insight");
        let entry = store.get(&id).expect("get").expect("row");
        assert!(entry.text.contains("reproduce races"), "{}", entry.text);
    }

    #[tokio::test]
    async fn downvotes_to_zero_delete_the_insight() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let id = apply_insight_op(
            &store,
            None,
            InsightOp::Add {
                text: "temporary insight".to_owned(),
            },
        )
        .expect("add")
        .expect("id");
        let kept = apply_insight_op(&store, Some(&id), InsightOp::Downvote)
            .expect("downvote 1")
            .expect("survives at 1");
        assert_eq!(kept, id);
        let entry = store.get(&id).expect("get").expect("row");
        assert_eq!(entry.insight_count, Some(1));
        let gone = apply_insight_op(&store, Some(&id), InsightOp::Downvote).expect("downvote 0");
        assert_eq!(gone, None);
        assert!(store.get(&id).expect("get").is_none(), "deleted at 0");
    }

    #[tokio::test]
    async fn upvote_and_edit_keep_count_semantics() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let id = apply_insight_op(
            &store,
            None,
            InsightOp::Add {
                text: "original wording".to_owned(),
            },
        )
        .expect("add")
        .expect("id");
        apply_insight_op(&store, Some(&id), InsightOp::Upvote).expect("upvote");
        apply_insight_op(
            &store,
            Some(&id),
            InsightOp::Edit {
                text: "rewritten wording".to_owned(),
            },
        )
        .expect("edit");
        let entry = store.get(&id).expect("get").expect("row");
        assert_eq!(entry.text, "rewritten wording");
        assert_eq!(
            entry.insight_count,
            Some(3),
            "2 start + 1 upvote, edit keeps count"
        );
    }

    fn sig(repo: &str, paths: &[&str], class: &str, errors: &[&str]) -> StateSignature {
        StateSignature {
            repo_id: repo.to_owned(),
            touched_paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            error_class: class.to_owned(),
            normalized_errors: errors.iter().map(|e| (*e).to_owned()).collect(),
        }
    }

    #[test]
    fn error_normalization_masks_paths_and_numbers_and_classifies() {
        let a = "error: No such file or directory (os error 2) at /srv/app/src/widget.rs:17";
        let b = "ENOENT: missing file crates/other.rs line 42";
        assert_eq!(classify_error_string(a), "not_found");
        assert_eq!(classify_error_string(b), "not_found");
        let norm = normalize_error_string(a);
        assert!(norm.contains("<path>"), "{norm}");
        assert!(norm.contains("<n>"), "{norm}");
        assert!(!norm.contains("widget"), "{norm}");
        assert!(!norm.contains("srv"), "{norm}");
        assert_eq!(normalize_repo_id("/home/x/My_Repo/"), "my-repo");
        assert_eq!(normalize_repo_id("/"), "unknown");
        assert_eq!(
            normalize_touched_path("/tmp/my-repo/src/a.rs", "/tmp/my-repo"),
            "src/a.rs"
        );
        assert_eq!(normalize_touched_path("justaword", "/tmp"), "");
    }

    #[test]
    fn pool_add_with_signature_keeps_pool_tags_and_adds_sig_tags() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let signature = sig(
            "my-repo",
            &["src/widget.rs"],
            "not_found",
            &["no such file or directory"],
        );
        let id = pool_add_with_signature(
            &store,
            "some-slug",
            "failure: read the config first",
            false,
            &signature,
        )
        .expect("pool");
        let entry = store.get(&id).expect("get").expect("row");
        assert_eq!(entry.tags[0], POOL_FAILURE_TAG);
        assert_eq!(entry.tags[1], "expel:some-slug");
        assert!(
            entry.tags.contains(&"sig-repo-my-repo".to_owned()),
            "{:?}",
            entry.tags
        );
        assert!(
            entry.tags.contains(&"sig-path-src-widget-rs".to_owned()),
            "{:?}",
            entry.tags
        );
        assert!(
            entry.tags.contains(&"sig-err-class-not-found".to_owned()),
            "{:?}",
            entry.tags
        );
        assert!(
            entry
                .tags
                .contains(&"sig-err-no-such-file-or-directory".to_owned()),
            "{:?}",
            entry.tags
        );
        // Pool semantics unchanged: invisible to default recall.
        let visible = store.recall("", 10).expect("recall");
        assert!(
            visible.iter().all(|e| e.id.to_string() != id),
            "pool entry stays out of default recall: {visible:?}"
        );
        // Legacy pool_add carries no sig tags at all.
        let legacy_id = pool_add(&store, "some-slug", "success: did it", true).expect("legacy");
        let legacy = store.get(&legacy_id).expect("get").expect("row");
        assert_eq!(legacy.tags.len(), 2, "{:?}", legacy.tags);
    }

    #[test]
    fn on_error_retrieval_matches_same_class_different_wording() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let stored = sig(
            "my-repo",
            &["src/widget.rs"],
            "not_found",
            &["no such file or directory (os error <n>) at <path>"],
        );
        let lesson_id = pool_add_with_signature(
            &store,
            "old-task-slug",
            "failure: config file was missing; create it before starting",
            false,
            &stored,
        )
        .expect("pool");
        // Same repo, differently worded not_found error.
        let query = sig("my-repo", &["src/widget.rs"], "", &[]);
        let hits = retrieve_on_error(
            &store,
            "ENOENT: missing file /elsewhere/deep.rs line 99",
            &query,
            5,
        );
        assert!(
            hits.iter().any(|e| e.id.to_string() == lesson_id),
            "same error class must find the lesson: {:?}",
            hits.iter().map(|e| e.text.clone()).collect::<Vec<_>>()
        );
        // Different repo context must NOT match, even with same class.
        let other = sig("other-repo", &["src/widget.rs"], "", &[]);
        let hits = retrieve_on_error(
            &store,
            "ENOENT: missing file /elsewhere/deep.rs line 99",
            &other,
            5,
        );
        assert!(
            hits.iter().all(|e| e.id.to_string() != lesson_id),
            "other repo must not match: {hits:?}"
        );
        // Unrelated error class must not surface the lesson either.
        let hits = retrieve_on_error(&store, "request timed out after 30s", &query, 5);
        assert!(
            hits.iter().all(|e| e.id.to_string() != lesson_id),
            "timeout must not match not_found lesson: {hits:?}"
        );
    }

    #[test]
    fn start_retrieval_matches_state_without_slug_equality() {
        let store = crate::store::MemoryStore::in_memory().expect("store");
        let stored = sig("my-repo", &["src/widget.rs"], "none", &[]);
        let id = pool_add_with_signature(
            &store,
            "completely-unrelated-slug",
            "success: rendering fix verified by the widget snapshot tests",
            true,
            &stored,
        )
        .expect("pool");
        let query = sig("my-repo", &["src/widget.rs"], "", &[]);
        let hits = retrieve_at_start(
            &store,
            "widget rendering is broken in src/widget.rs snapshot tests",
            &query,
            5,
        );
        assert!(
            hits.iter().any(|e| e.id.to_string() == id),
            "state match must not need slug equality: {:?}",
            hits.iter().map(|e| e.text.clone()).collect::<Vec<_>>()
        );
        let other_repo = sig("other-repo", &["src/widget.rs"], "", &[]);
        let hits = retrieve_at_start(
            &store,
            "widget rendering is broken in src/widget.rs snapshot tests",
            &other_repo,
            5,
        );
        assert!(
            hits.iter().all(|e| e.id.to_string() != id),
            "other repo must not match at start either: {hits:?}"
        );
    }
}
