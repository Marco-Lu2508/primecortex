//! Scoped lesson store (Opus masterplan phase 2.1 pre-stage, Q6.5–Q6.7):
//! provenance-gated lesson writes, scope- and error-signature retrieval
//! ranked by attributed outcomes, a probation flag for unverified-by-use
//! lessons, and negative-attribution pruning. This is the *store +
//! API + tests* foundation only: nothing injects lessons automatically
//! yet — wiring into the agent loop is a follow-up task, and the caller
//! decides per injection whether probation lessons are eligible (see
//! [`ScopeOptions::include_probation`]).
//!
//! ## Schema decision: dedicated lesson records (not tags)
//!
//! Lessons live in their own records inside the same pure-Rust store
//! file as [`crate::store::MemoryStore`] (the engine's `lessons` map).
//! Dedicated records — rather than encoding lessons as
//! tagged `memory_entries` rows like the playbook does — because
//! lessons carry structured, queryable state the ranking and pruning
//! rules need: attribution counters (`helpful`/`harmful`/`injections`)
//! that must update atomically, a normalized `error_signature`, a
//! `scope_glob`, trigger, provenance and probation. Encoding counters
//! in entry-text suffixes (playbook style) would force read-modify-
//! write parsing on every outcome and make scope/error scans parse
//! text; dedicated records keep every hot path a typed map operation
//! and leave memory-entry recall untouched.
//!
//! ## Write gate (Q6.7)
//!
//! [`MemoryStore::upsert_lesson`] refuses any lesson whose
//! `provenance.verified_outcome` is false: only sessions with a verified
//! outcome may write lessons. Counters and the probation flag are
//! store-owned: an insert always starts at 0/0/0 with `probation = true`
//! regardless of what the caller passed, and a replace (same id)
//! preserves the stored counters, probation state and `created_at` —
//! callers can edit text/scope/trigger/signature/provenance, never seed
//! or reset their own track record.
//!
//! ## Ranking (Q6.5 adaptation)
//!
//! Opus ranks scoped injection by
//! `(followed & passed − injected & failed) / injected` with recency
//! decay. Here the counters are stored directly:
//! [`Lesson::attribution_score`] is `(helpful − harmful) / injections`
//! (neutral 0.0 with no injections yet), and [`Lesson::rank_score`]
//! adds a small recency term (`LESSON_RECENCY_WEIGHT` ×
//! [`crate::rank::recency_score`] over `last_used_at`, 30-day half-life)
//! so recency only breaks near-ties — it can never outrank a proven
//! attribution gap. [`MemoryStore::record_injection`] is the single
//! place counters move: `injections` always grows; `helpful` grows iff
//! `followed && task_passed`; `harmful` grows iff
//! `followed && !task_passed`. An injected-but-not-followed lesson is
//! the probation A/B control arm — without a causal path from lesson
//! to outcome it must count neither way.
//!
//! ## Probation (Q6.7)
//!
//! New lessons are on probation. The store only *flags* them; whether a
//! probation lesson may be injected (and at what fraction — Opus
//! suggests ≤ ½ randomized) is the caller's decision via
//! [`ScopeOptions`]. Probation graduates inside
//! [`MemoryStore::record_injection`] once the lesson has at least
//! `LESSON_PROBATION_MIN_INJECTIONS` (20) injections with
//! `helpful > harmful` and `helpful >= 1` (Wave 4 learning v2).
//!
//! ## Write-gate specificity (Wave 4 learning v2)
//!
//! [`MemoryStore::upsert_lesson`] additionally refuses a non-`force`
//! lesson whose text fails [`check_lesson_specificity`] (concrete
//! mechanism tokens required — template boilerplate never becomes an
//! injectable lesson). `force` lessons (placebo/oracle seeding paths)
//! are exempt from this gate; the exemption is part of the snapshot
//! inputs' contract documented on [`lesson_content_hash`] (`force`
//! itself rides the content hash, so exempt lessons stay hash-visible
//! and pilot config hashes stay comparable).
//!
//! ## Quarantine + shadow evidence (Wave 4 learning v2)
//!
//! The first verified harmful attribution (`followed && !task_passed`)
//! on a `verified_outcome` lesson sets `quarantined = true`:
//! quarantined lessons are excluded from
//! [`MemoryStore::lessons_for_scope`]/[`MemoryStore::lessons_for_error`]
//! (force lessons exempt, as with every other retrieval filter) and
//! are pruned by the unchanged [`MemoryStore::prune_lessons_at`] rule.
//! `quarantined` rides [`lesson_store_snapshot_hash`] next to
//! `probation`, so hashes change honestly. `shadow_eligible` counts
//! would-be injections logged as shadow rows (see
//! [`MemoryStore::record_lesson_shadow`]).
//!
//! ## Force (pc24 forced placebo)
//!
//! [`Lesson::force`] (additive, `#[serde(default)]` = `false` for
//! pre-existing serialized lessons) marks a
//! lesson that retrieval must return **unfiltered by scope and
//! probation**: a force lesson matches every
//! [`MemoryStore::lessons_for_scope`] path (its `scope_glob` is
//! ignored for matching) and every non-empty
//! [`MemoryStore::lessons_for_error`] query (its stored signature is
//! ignored, tier below near matches), and
//! [`ScopeOptions::include_probation`] does not exclude it. Force
//! does **not** bypass: the result `limit`, the trigger filter, the
//! agent's stale-scope check (literal scope prefix must exist when
//! it references a concrete path), the per-event block/top-k caps or
//! the global injection budget. Force exists so the paired pilot's
//! placebo arm can really inject foreign-family lessons (before
//! pc24 the scope gate filtered every one and placebo was a second
//! off arm); `force` is a caller-owned content field like `text` —
//! `upsert_lesson` persists the caller's value on insert and on
//! replace — and it rides [`lesson_content_hash`], so flipping it
//! changes the store snapshot/config hash.
//!
//! ## Sub-trajectories (pc27)
//!
//! [`LessonProvenance::sub_trajectory`] marks a lesson mined from a
//! verified fail→fix→pass segment inside one (possibly failed)
//! episode. The whole-episode gate is unchanged:
//! `verified_outcome` stays `false` for such lessons (never
//! upgraded — the episode as a whole did not verify), and
//! [`MemoryStore::upsert_lesson`] admits them through the
//! `sub_trajectory` flag instead. The flag is provenance, not
//! content: it does not ride [`lesson_content_hash`] (unlike
//! `force`, it changes no retrieval semantics) and pre-pc27 records
//! read back `false` via the serde default.

use crate::expel::normalize_error_string;
use crate::rank::recency_score;
use crate::store::MemoryStore;
use crate::store::api::{T_LESSONS, db_err, entry_key, write_tx};
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Injections a lesson needs before negative attribution can prune it
/// (Q6.7: auto-delete on negative attribution from n ≥ 10).
pub const LESSON_PRUNE_MIN_INJECTIONS: i64 = 10;
/// Injections needed (with `helpful > harmful` and `helpful >= 1`) to
/// leave probation (Wave 4 learning v2 tightened this from 10: a
/// lesson must survive 20 attributed injections before it graduates;
/// pruning keeps [`LESSON_PRUNE_MIN_INJECTIONS`] semantics).
pub const LESSON_PROBATION_MIN_INJECTIONS: i64 = 20;
/// A never-injected lesson is pruned once it has been unused this long
/// (90 days): probation lessons nobody ever injected must not
/// accumulate without bound.
pub const LESSON_TTL_SECS: i64 = 90 * 24 * 60 * 60;
/// Hard cap on lessons per scope glob (T32 anti-junk): an insert that
/// would exceed it is refused with `InvalidInput` naming the scope.
/// Replaces by id never grow the count and stay allowed.
pub const MAX_LESSONS_PER_SCOPE: usize = 50;
/// Minimum Jaccard similarity (over normalized-signature tokens) for a
/// non-exact error-signature match to count as a near match.
pub const LESSON_ERROR_NEAR_JACCARD: f64 = 0.6;
/// Weight of the recency tie-break term in [`Lesson::rank_score`].
/// Deliberately small: attribution decides, recency only orders
/// near-equal lessons (and fresh zero-injection lessons among
/// themselves).
pub const LESSON_RECENCY_WEIGHT: f32 = 0.1;
/// Half-life (seconds) of the recency term in [`Lesson::rank_score`].
pub const LESSON_RECENCY_HALF_LIFE_SECS: i64 = 30 * 24 * 60 * 60;

/// When a lesson becomes eligible for retrieval (Q6.5/Q6.6 triggers).
/// Stored as `task_start` / `first_touch` / `on_failure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LessonTrigger {
    /// Retrieve at task start (task + repo scope known).
    TaskStart,
    /// Retrieve on first touch of a path matching the lesson's scope.
    FirstTouch,
    /// Retrieve when a failure matches the lesson's error signature.
    OnFailure,
}

impl LessonTrigger {
    /// Stable storage string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TaskStart => "task_start",
            Self::FirstTouch => "first_touch",
            Self::OnFailure => "on_failure",
        }
    }

    /// Parse a storage string. Unknown values (e.g. written by a newer
    /// schema) fall back to [`Self::TaskStart`] so reads never fail on
    /// a foreign trigger label.
    #[must_use]
    pub fn parse(stored: &str) -> Self {
        match stored {
            "first_touch" => Self::FirstTouch,
            "on_failure" => Self::OnFailure,
            _ => Self::TaskStart,
        }
    }
}

/// Store mode for the lesson store (Opus Runde 3, Punkte 1+5):
/// frozen-store test arms must not let a test run write back into the
/// store it reads. The mode lives beside the lessons (not in the
/// profile/memory-entry paths, which share the same store file but
/// are a different surface) and is enforced by the agent loop:
///
/// - [`Off`](Self::Off): no lesson injection, no lesson writes, no
///   attribution — behaves exactly like an empty store.
/// - [`ReadOnly`](Self::ReadOnly): lessons inject (and are logged)
///   from the frozen snapshot, but NOTHING is written: distilled
///   lessons are refused and attribution is a frozen read
///   ([`MemoryStore::record_injection_frozen`]) — counters and
///   `last_used_at` never move, so the snapshot hash taken at turn
///   start still describes the store at turn end. Probation never
///   graduates under a frozen store (graduation is a counter write).
/// - [`ReadWrite`](Self::ReadWrite, default): previous behaviour —
///   inject, attribute (`record_injection` moves counters) and write
///   verified distilled lessons.
/// - [`Holdout`](Self::Holdout, Opus Runde 6 Q4): production
///   repeat-mistake holdout. Retrieval runs exactly as under
///   `ReadWrite`, but NOTHING is injected: every lesson that would
///   have rendered is logged as a shadow row (`included = false`,
///   provenance `store:shadow`). Writes continue (distillation is
///   NOT arm-biased — the store must not learn differently because a
///   session is held out); attribution never runs for shadow lessons
///   (nothing was rendered, so no credit can move — under
///   `Holdout` the rendered list is always empty by construction).
///
/// Env spelling (`PRIMECORTEX_LESSON_STORE`, parsed by the CLI):
/// `off` / `readonly` / `readwrite` (also `read-only` / `read_only`
/// and `read-write` / `read_write`, case-insensitive, trimmed), plus
/// `holdout` (Opus Runde 6 Q4; a session-factory assignment — NOT a
/// per-process arm switch, see `primecortex_core::holdout` docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LessonStoreMode {
    /// No injection, no writes, no attribution (empty-store arm).
    Off,
    /// Inject from the frozen store; refuse every write, freeze all
    /// counters (frozen-store arm).
    ReadOnly,
    /// Inject + attribute + write, as before this enum existed.
    #[default]
    ReadWrite,
    /// Production holdout arm (Opus Runde 6 Q4): shadow retrieval —
    /// retrieval runs, nothing renders, would-be injections are
    /// logged `included = false` with provenance `store:shadow`;
    /// writes/distillation continue, attribution never moves (no
    /// rendered lessons exist in this arm by construction).
    Holdout,
}

impl LessonStoreMode {
    /// Stable wire label: `off` / `readonly` / `readwrite` (the env
    /// spelling). Note this deliberately differs from the serde
    /// (`read_only` / `read_write`) spelling above.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ReadOnly => "readonly",
            Self::ReadWrite => "readwrite",
            Self::Holdout => "holdout",
        }
    }

    /// Parse an env value (`PRIMECORTEX_LESSON_STORE`): trimmed,
    /// case-insensitive `off`, `readonly` (also `read-only` /
    /// `read_only`), `readwrite` (also `read-write` / `read_write`)
    /// or `holdout`.
    /// Unset/empty/unknown values return `None` so the caller keeps
    /// its default (unknown values never silently flip an arm).
    #[must_use]
    pub fn from_env_value(value: Option<&str>) -> Option<Self> {
        match value?.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "readonly" | "read-only" | "read_only" => Some(Self::ReadOnly),
            "readwrite" | "read-write" | "read_write" => Some(Self::ReadWrite),
            "holdout" => Some(Self::Holdout),
            _ => None,
        }
    }

    /// Whether lessons may be injected under this mode (`Off` never —
    /// the empty-store arm). `Holdout` returns `true` here in the
    /// narrow sense that RETRIEVAL runs (it is not skipped like
    /// `Off`); the holdout arm then suppresses every render and logs
    /// shadow rows instead (see [`Self::Holdout`]).
    #[must_use]
    pub const fn allows_injection(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Whether distilled lessons may be written under this mode
    /// (`ReadWrite` and `Holdout` — writes/distillation continue in
    /// BOTH holdout arms so the store is not arm-biased, Opus Runde
    /// 6 Q4; `Off` and the frozen `ReadOnly` arm both refuse).
    #[must_use]
    pub const fn allows_writes(self) -> bool {
        matches!(self, Self::ReadWrite | Self::Holdout)
    }

    /// Whether attribution may move counters under this mode (only
    /// `ReadWrite`; `ReadOnly` attributes through the frozen read,
    /// `Holdout` renders nothing so there is never anything to
    /// attribute, `Off` not at all).
    #[must_use]
    pub const fn allows_attribution(self) -> bool {
        matches!(self, Self::ReadWrite)
    }

    /// Whether this is the frozen-store arm (`ReadOnly`).
    #[must_use]
    pub const fn is_frozen(self) -> bool {
        matches!(self, Self::ReadOnly)
    }

    /// Whether this is the production-holdout arm (`Holdout`, Opus
    /// Runde 6 Q4): shadow retrieval — retrieval runs, nothing
    /// renders, would-be injections log as `store:shadow`.
    #[must_use]
    pub const fn is_holdout(self) -> bool {
        matches!(self, Self::Holdout)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Content hash of one lesson: SHA-256 (hex) over the canonical JSON
/// of its content fields (`text`, `scope_glob`, `trigger`,
/// `error_signature`, `force`). Provenance, counters, probation and the
/// store timestamps are deliberately NOT content: text edits change
/// the hash, attribution (counters/probation) does not — the
/// snapshot hash below carries those separately, so a content edit
/// and a counter move are distinguishable in the snapshot inputs.
/// `force` IS content (pc24): flipping it changes the hash, so a
/// forced-placebo store can never hash-equal the same lessons
/// unforced — the pilot config hash distinguishes the arms. Force
/// lessons are also exempt from the Wave 4 specificity write gate in
/// [`MemoryStore::upsert_lesson`]; that exemption changes no hash
/// field (this fn's inputs are unchanged) and is counted here: an
/// exempt lesson is visible in the snapshot exactly through its
/// `force=true` content bit.
#[must_use]
pub fn lesson_content_hash(lesson: &Lesson) -> String {
    let canonical = serde_json::json!({
        "text": lesson.text,
        "scope_glob": lesson.scope_glob,
        "trigger": lesson.trigger.as_str(),
        "error_signature": lesson.error_signature,
        "force": lesson.force,
    });
    // serde_json without `preserve_order` sorts object keys (BTreeMap),
    // so this serialization is canonical across processes.
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex(&bytes)
}

/// Store snapshot hash (Opus Runde 3, Punkt 5 — freeze + assert
/// identity): SHA-256 (hex) over the canonical JSON of the lessons
/// sorted by `id`, each row carrying `(id, content_hash, counters,
/// probation, quarantined)` — see [`lesson_content_hash`] for the
/// content part.
/// Deterministic: the same lessons in any input order give the same
/// hash, and equal stores in two processes give equal hashes (no
/// timestamps, no map iteration order). Any content edit, counter
/// move, probation flip, insert or delete changes the hash; a
/// purely re-ordered read does not. The empty store hashes the
/// canonical empty list (a fixed, well-defined constant).
#[must_use]
pub fn lesson_store_snapshot_hash(lessons: &[Lesson]) -> String {
    let mut sorted: Vec<&Lesson> = lessons.iter().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let rows: Vec<serde_json::Value> = sorted
        .iter()
        .map(|l| {
            serde_json::json!({
                "id": l.id,
                "content_hash": lesson_content_hash(l),
                "helpful": l.helpful,
                "harmful": l.harmful,
                "injections": l.injections,
                "probation": l.probation,
                "quarantined": l.quarantined,
            })
        })
        .collect();
    let canonical = serde_json::json!({ "lessons": rows });
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex(&bytes)
}

/// Where a lesson came from and whether its source session's outcome
/// was verified. Only verified outcomes may enter the store (Q6.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonProvenance {
    /// Trace/session-trace reference of the run that produced the lesson.
    pub trace_ref: String,
    /// Source session identifier.
    pub source_session: String,
    /// Unix seconds when the source session produced the lesson.
    pub created_at: i64,
    /// True only when the source session ended in a verified outcome.
    pub verified_outcome: bool,
    /// True iff this lesson was mined from a verified
    /// sub-trajectory (fail→fix→pass segment) inside a possibly
    /// failed episode (pc27). Such lessons carry
    /// `verified_outcome = false` — the whole episode did not
    /// verify — and enter the store through this flag instead
    /// (see module docs "Sub-trajectories").
    /// `#[serde(default)]` keeps pre-pc27 serialized provenances
    /// deserializing as `false`.
    #[serde(default)]
    pub sub_trajectory: bool,
    /// True iff the model itself saved this lesson mid-turn via
    /// `memory.add` (kind `lesson`, T32 agentic path): no episode
    /// verified it, so `verified_outcome` stays `false` and the
    /// store admits the row through this flag instead (specificity
    /// gate and attribution/quarantine still apply in full).
    /// `#[serde(default)]` keeps pre-T32 serialized provenances
    /// deserializing as `false`.
    #[serde(default)]
    pub agent_reported: bool,
}

impl LessonProvenance {
    /// Provenance for a verified-outcome session.
    #[must_use]
    pub fn verified(
        trace_ref: impl Into<String>,
        source_session: impl Into<String>,
        created_at: i64,
    ) -> Self {
        Self {
            trace_ref: trace_ref.into(),
            source_session: source_session.into(),
            created_at,
            verified_outcome: true,
            sub_trajectory: false,
            agent_reported: false,
        }
    }

    /// Provenance for a verified sub-trajectory mined from a
    /// (possibly failed) episode (pc27): `verified_outcome` stays
    /// `false` — the whole-episode gate is unchanged — and the
    /// store's write gate admits the lesson through this flag
    /// instead (see module docs "Sub-trajectories").
    #[must_use]
    pub fn sub_trajectory(
        trace_ref: impl Into<String>,
        source_session: impl Into<String>,
        created_at: i64,
    ) -> Self {
        Self {
            trace_ref: trace_ref.into(),
            source_session: source_session.into(),
            created_at,
            verified_outcome: false,
            sub_trajectory: true,
            agent_reported: false,
        }
    }

    /// Provenance for a lesson the model saved mid-turn via
    /// `memory.add` (T32): `verified_outcome` and `sub_trajectory`
    /// stay `false` — no episode evidence backs it — and the store
    /// admits the row through the `agent_reported` flag (see
    /// [`MemoryStore::upsert_lesson`]).
    #[must_use]
    pub fn agent_reported(
        trace_ref: impl Into<String>,
        source_session: impl Into<String>,
        created_at: i64,
    ) -> Self {
        Self {
            trace_ref: trace_ref.into(),
            source_session: source_session.into(),
            created_at,
            verified_outcome: false,
            sub_trajectory: false,
            agent_reported: true,
        }
    }
}

/// One scoped, provenance-carrying lesson with attribution counters.
///
/// `scope_glob` is a path glob: `""` (or `"**"`) is global,
/// `crates/foo/**` matches a subtree, a pattern without `/` such as
/// `*.sql` matches against the file name at any depth, otherwise `*`
/// matches within one path segment and `**` matches zero or more
/// segments (see the module docs / `scope_matches`). Backslashes are
/// normalized to `/` on write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lesson {
    /// Lesson id; empty on a fresh candidate (the store generates one
    /// on insert). Re-upserting an existing id replaces the lesson's
    /// content fields but preserves counters/probation/`created_at`.
    pub id: String,
    /// Lesson text (the actual guidance).
    pub text: String,
    /// Path glob this lesson applies to; empty = global.
    pub scope_glob: String,
    /// Retrieval trigger.
    pub trigger: LessonTrigger,
    /// Normalized error signature ([`normalize_error_string`], the pc12
    /// normalization) for `on_failure` lessons; `None` otherwise.
    /// Normalization happens on write — callers pass the raw error.
    pub error_signature: Option<String>,
    /// Origin + verified-outcome gate.
    pub provenance: LessonProvenance,
    /// Times injected, followed and the task passed.
    pub helpful: i64,
    /// Times injected, followed and the task failed.
    pub harmful: i64,
    /// Total injections recorded via
    /// [`MemoryStore::record_injection`].
    pub injections: i64,
    /// True until the lesson graduates by positive attribution (see
    /// module docs). Store-owned: forced `true` on insert, preserved
    /// on replace.
    pub probation: bool,
    /// Force-include flag (pc24; see module docs "Force"): retrieval
    /// returns this lesson regardless of scope-glob mismatch and
    /// probation. Caller-owned content (persisted by `upsert_lesson`
    /// on insert and replace, unlike store-owned probation);
    /// `#[serde(default)]` keeps pre-pc24 serialized lessons
    /// deserializing as `false`. Does NOT bypass the agent's
    /// stale-scope check, trigger filter, top-k/block caps or the
    /// global injection budget.
    #[serde(default)]
    pub force: bool,
    /// Quarantine flag (Wave 4 learning v2): set on the first verified
    /// harmful attribution for `verified_outcome` lessons; quarantined
    /// lessons are excluded from retrieval (force lessons exempt).
    /// Store-owned like `probation` (forced `false` on insert,
    /// preserved on replace); `#[serde(default)]` keeps pre-v2
    /// serialized lessons deserializing as `false`. Rides
    /// [`lesson_store_snapshot_hash`] next to `probation`.
    #[serde(default)]
    pub quarantined: bool,
    /// Shadow-evidence counter (Wave 4 learning v2): incremented via
    /// [`MemoryStore::record_lesson_shadow`] when a would-be injection
    /// of this lesson is logged as a shadow row. Store-owned (starts
    /// at 0, preserved on replace); `#[serde(default)]` = 0 for
    /// pre-v2 serialized lessons.
    #[serde(default)]
    pub shadow_eligible: i64,
    /// Unix seconds the lesson entered the store (preserved on replace).
    pub created_at: i64,
    /// Unix seconds of last injection (insert time until first use).
    pub last_used_at: i64,
}

impl Lesson {
    /// A fresh candidate lesson: empty id (store-generated on upsert),
    /// global scope, `task_start` trigger, zeroed counters, on
    /// probation. Zero timestamps are filled by the store on insert.
    #[must_use]
    pub fn new(text: impl Into<String>, provenance: LessonProvenance) -> Self {
        let created_at = provenance.created_at;
        Self {
            id: String::new(),
            text: text.into(),
            scope_glob: String::new(),
            trigger: LessonTrigger::TaskStart,
            error_signature: None,
            provenance,
            helpful: 0,
            harmful: 0,
            injections: 0,
            probation: true,
            force: false,
            quarantined: false,
            shadow_eligible: 0,
            created_at,
            last_used_at: created_at,
        }
    }

    /// Attributed quality: `(helpful − harmful) / injections`, the
    /// stored-counter form of Opus Q6.5's
    /// `(followed & passed − injected & failed) / injected`. Neutral
    /// 0.0 before the first injection.
    #[must_use]
    pub fn attribution_score(&self) -> f32 {
        if self.injections <= 0 {
            0.0
        } else {
            (self.helpful - self.harmful) as f32 / self.injections as f32
        }
    }

    /// Scope ranking score at instant `now`: attribution plus a small
    /// recency term over `last_used_at` (see module docs).
    #[must_use]
    pub fn rank_score(&self, now: i64) -> f32 {
        self.attribution_score()
            + LESSON_RECENCY_WEIGHT
                * recency_score(self.last_used_at, now, LESSON_RECENCY_HALF_LIFE_SECS)
    }
}

/// Options for [`MemoryStore::lessons_for_scope_opts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeOptions {
    /// Whether probation lessons are eligible. This is the caller's
    /// probation gate (Opus Q6.7 suggests injecting probation lessons
    /// at a randomized fraction ≤ ½ for A/B attribution): the store
    /// returns probation lessons flagged and lets the caller decide —
    /// `false` excludes them outright, `true` admits all of them.
    /// Exception (pc24): `force` lessons are admitted either way —
    /// force bypasses this gate (see module docs "Force").
    pub include_probation: bool,
    /// Maximum lessons returned; 0 = no cap. The cap applies to
    /// force lessons too (they are truncated after ranking, like
    /// every other lesson).
    pub limit: usize,
}

impl Default for ScopeOptions {
    fn default() -> Self {
        Self {
            include_probation: true,
            limit: 0,
        }
    }
}

/// Counter for generated lesson ids (uniqueness within the process;
/// combined with a nanosecond timestamp + text hash across processes).
static LESSON_ID_SEQ: AtomicU64 = AtomicU64::new(0);

fn generate_lesson_id(text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = LESSON_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    nanos.hash(&mut hasher);
    seq.hash(&mut hasher);
    format!("lesson-{nanos:x}-{seq:x}-{:x}", hasher.finish())
}

/// All stored lessons (id order), after the freshness check.
fn load_all_lessons(store: &MemoryStore) -> Result<Vec<Lesson>> {
    let rows = store
        .db_handle()
        .scan_prefix(T_LESSONS, b"")
        .map_err(db_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for (_, bytes) in rows {
        out.push(
            serde_json::from_slice::<Lesson>(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("lesson decode: {e}")))?,
        );
    }
    Ok(out)
}

/// Normalize a candidate path for glob matching: forward slashes, no
/// leading `./` or `/`.
fn normalize_path(raw: &str) -> String {
    let mut p = raw.trim().replace('\\', "/");
    while let Some(rest) = p.strip_prefix("./") {
        p = rest.to_owned();
    }
    p.trim_start_matches('/').to_owned()
}

/// Match one path segment against a pattern segment with `*` (any run)
/// and `?` (exactly one char). Classic greedy wildcard matching.
fn segment_matches(pattern: &str, segment: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let seg: Vec<char> = segment.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star, mut retry) = (usize::MAX, 0usize);
    while si < seg.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == seg[si]) {
            pi += 1;
            si += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star = pi;
            retry = si;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            retry += 1;
            si = retry;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

/// Segment-wise path match: `**` matches zero or more whole segments,
/// every other pattern segment must match exactly one path segment via
/// [`segment_matches`].
fn segments_match(pattern: &[&str], path: &[&str]) -> bool {
    if pattern.is_empty() {
        return path.is_empty();
    }
    if pattern[0] == "**" {
        // `**` consumes 0..=remaining segments; try shortest first.
        return (0..=path.len()).any(|skip| segments_match(&pattern[1..], &path[skip..]));
    }
    !path.is_empty()
        && segment_matches(pattern[0], path[0])
        && segments_match(&pattern[1..], &path[1..])
}

/// Whether `path` falls under `scope_glob`. Rules: empty pattern =
/// global; a pattern without `/` matches the file name (last segment)
/// at any depth (`*.sql`); otherwise segment-wise matching with `**`
/// (`crates/foo/**`, `**/*.sql`). Public for the core holdout
/// signature builder (`primecortex_core::holdout`), which needs the
/// exact same scope semantics the store retrieves with.
#[must_use]
pub fn scope_matches(scope_glob: &str, path: &str) -> bool {
    // T32 structure fingerprints/subjects: an `fpws:`/`fpweb:` or
    // `subj:` pattern (or probe) matches only via the structure
    // predicate — never as a filename/segment glob.
    if crate::subject::is_structure_scope(scope_glob) || crate::subject::is_structure_scope(path) {
        return crate::subject::structure_scope_matches(scope_glob, path);
    }
    let pattern = normalize_path(scope_glob);
    if pattern.is_empty() {
        return true;
    }
    let path = normalize_path(path);
    if !pattern.contains('/') {
        let file_name = path.rsplit('/').next().unwrap_or(&path);
        return segment_matches(&pattern, file_name);
    }
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    segments_match(&pat_segs, &path_segs)
}

/// Deduplicated whitespace tokens of a normalized error signature.
fn error_tokens(normalized: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in normalized.split_whitespace() {
        if !out.iter().any(|t| t == token) {
            out.push(token.to_owned());
        }
    }
    out
}

/// Jaccard similarity of two token sets (0.0 when both are empty — an
/// empty signature must never near-match).
fn jaccard(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let intersection = a.iter().filter(|t| b.contains(t)).count();
    let union = a.len() + b.len() - intersection;
    intersection as f64 / union as f64
}

/// Three-valued turn outcome for injection attribution (LEARN-3):
/// most turns carry NO verification evidence either way, and an
/// unverified turn must be neutral — only a verified pass helps and
/// only a verified failure (explicit checker/eval failure) harms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectionOutcome {
    /// The turn was verified successful (real evidence).
    Passed,
    /// The turn was verified failed (explicit checker failure).
    Failed,
    /// No verification evidence either way: neutral. Touches only
    /// `injections`/`last_used_at` — never `helpful`/`harmful`, never
    /// quarantine.
    Unknown,
}

impl MemoryStore {
    /// Insert or replace a lesson. Returns the id of the stored row
    /// (generated when the caller left it empty).
    ///
    /// Honest gate: a lesson whose provenance is not
    /// `verified_outcome` is rejected with
    /// [`PrimeCortexError::InvalidInput`] — unverified sessions cannot
    /// write lessons (Q6.7), and a rejected write is an error, never a
    /// silent no-op or a downgrade. pc27 exception: a lesson whose
    /// provenance is `sub_trajectory` (verified fail→fix→pass
    /// segment, whole-episode `verified_outcome` still `false`) is
    /// admitted through that flag instead — the whole-episode gate
    /// itself is unchanged (see module docs "Sub-trajectories").
    /// Empty text is rejected the same way. Wave 4 learning v2
    /// specificity gate: a non-`force` lesson whose text fails
    /// [`check_lesson_specificity`] is refused with
    /// [`PrimeCortexError::InvalidInput`] naming the verdict reason
    /// (template boilerplate never becomes injectable); `force`
    /// lessons (placebo/oracle seeding paths) stay exempt — see
    /// [`lesson_content_hash`] docs.
    ///
    /// Store-owned fields (see module docs): insert forces counters to
    /// zero and `probation = true`; replace by id preserves counters,
    /// probation and `created_at`. `force` is caller-owned content
    /// (pc24): the caller's value is persisted on insert and replace.
    /// `error_signature` is normalized with
    /// the pc12 [`normalize_error_string`] rule (empty after
    /// normalization stores as `None`). Zero timestamps default to the
    /// provenance instant / now. The whole write is one transaction.
    pub fn upsert_lesson(&self, lesson: &Lesson) -> Result<String> {
        if !lesson.provenance.verified_outcome
            && !lesson.provenance.sub_trajectory
            && !lesson.provenance.agent_reported
        {
            return Err(PrimeCortexError::InvalidInput(format!(
                "lesson refused: provenance is not verified_outcome \
                 (trace_ref={:?}, source_session={:?}); \
                 only verified sessions may write lessons",
                lesson.provenance.trace_ref, lesson.provenance.source_session
            )));
        }
        if lesson.text.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "lesson refused: text is empty".into(),
            ));
        }
        let now = chrono::Utc::now().timestamp();
        let scope_glob = normalize_path(&lesson.scope_glob);
        let error_signature = lesson
            .error_signature
            .as_deref()
            .map(normalize_error_string)
            .filter(|s| !s.is_empty());
        if !lesson.force {
            let verdict =
                check_lesson_specificity(&lesson.text, &scope_glob, error_signature.as_deref());
            if !verdict.passed {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "lesson refused: specificity check failed ({})",
                    verdict.reason
                )));
            }
        }
        // T32 anti-junk (new rows only — a replace by id keeps its
        // identity and never grows the scope): dedupe by normalized
        // text + scope, and cap lessons per scope. The scan runs
        // before the write transaction; concurrent handles on the
        // same file can race the count by the in-flight write, which
        // the documented cap tolerates (it is a junk bound, not a
        // security invariant).
        if lesson.id.trim().is_empty() {
            let all = load_all_lessons(self)?;
            let normalized_new = crate::rank::normalize_text(&lesson.text);
            if let Some(dup) = all.iter().find(|l| {
                l.scope_glob == scope_glob && crate::rank::normalize_text(&l.text) == normalized_new
            }) {
                return Ok(dup.id.clone());
            }
            let in_scope = all.iter().filter(|l| l.scope_glob == scope_glob).count();
            if in_scope >= MAX_LESSONS_PER_SCOPE {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "lesson refused: scope {scope_glob:?} already holds \
                     {MAX_LESSONS_PER_SCOPE} lessons (per-scope cap)"
                )));
            }
        }
        let id = if lesson.id.trim().is_empty() {
            generate_lesson_id(&lesson.text)
        } else {
            lesson.id.clone()
        };
        write_tx(self.db_handle(), |tx| {
            let existing: Option<Lesson> =
                tx.get_json(T_LESSONS, &entry_key(&id)).map_err(db_err)?;
            let row = match &existing {
                Some(existing) => {
                    let new_last_used = if lesson.last_used_at != 0 {
                        lesson.last_used_at
                    } else {
                        existing.last_used_at
                    };
                    Lesson {
                        id: id.clone(),
                        text: lesson.text.clone(),
                        scope_glob: scope_glob.clone(),
                        trigger: lesson.trigger,
                        error_signature: error_signature.clone(),
                        provenance: lesson.provenance.clone(),
                        helpful: existing.helpful,
                        harmful: existing.harmful,
                        injections: existing.injections,
                        probation: existing.probation,
                        force: lesson.force,
                        quarantined: existing.quarantined,
                        shadow_eligible: existing.shadow_eligible,
                        created_at: existing.created_at,
                        last_used_at: new_last_used,
                    }
                }
                None => {
                    let created_eff = if lesson.created_at != 0 {
                        lesson.created_at
                    } else if lesson.provenance.created_at != 0 {
                        lesson.provenance.created_at
                    } else {
                        now
                    };
                    let provenance_created = if lesson.provenance.created_at != 0 {
                        lesson.provenance.created_at
                    } else {
                        created_eff
                    };
                    let last_used = if lesson.last_used_at != 0 {
                        lesson.last_used_at
                    } else {
                        created_eff
                    };
                    let mut provenance = lesson.provenance.clone();
                    provenance.created_at = provenance_created;
                    Lesson {
                        id: id.clone(),
                        text: lesson.text.clone(),
                        scope_glob: scope_glob.clone(),
                        trigger: lesson.trigger,
                        error_signature: error_signature.clone(),
                        provenance,
                        helpful: 0,
                        harmful: 0,
                        injections: 0,
                        probation: true,
                        force: lesson.force,
                        quarantined: false,
                        shadow_eligible: 0,
                        created_at: created_eff,
                        last_used_at: last_used,
                    }
                }
            };
            tx.put_json(T_LESSONS, &entry_key(&id), &row)
                .map_err(db_err)?;
            Ok(id.clone())
        })
    }

    /// Fetch one lesson by id.
    pub fn get_lesson(&self, id: &str) -> Result<Option<Lesson>> {
        match self
            .db_handle()
            .get(T_LESSONS, &entry_key(id))
            .map_err(db_err)?
        {
            Some(bytes) => {
                Ok(Some(serde_json::from_slice(&bytes).map_err(|e| {
                    PrimeCortexError::Storage(format!("lesson decode: {e}"))
                })?))
            }
            None => Ok(None),
        }
    }

    /// All lessons whose `scope_glob` matches `path` (empty/global
    /// scope matches everything), ranked by
    /// [`Lesson::rank_score`] (attribution first, recency as
    /// tie-break). Probation lessons are included and flagged — the
    /// caller decides eligibility; use
    /// [`MemoryStore::lessons_for_scope_opts`] to filter them out.
    /// Exception (pc24): `force` lessons match **every** path,
    /// regardless of their `scope_glob` (see module docs "Force").
    pub fn lessons_for_scope(&self, path: &str) -> Result<Vec<Lesson>> {
        self.lessons_for_scope_opts(path, &ScopeOptions::default())
    }

    /// [`MemoryStore::lessons_for_scope`] with probation filtering and
    /// a result cap (`opts.limit == 0` = no cap). Lessons are sorted
    /// best-first; each row's `probation` flag rides along so callers
    /// can apply their own probation fraction (e.g. inject probation
    /// lessons only every other time) without a second query.
    /// `force` lessons bypass both the scope match and the probation
    /// filter (pc24, module docs "Force"); the limit still caps the
    /// ranked result, force lessons included. Quarantined lessons
    /// (Wave 4) are excluded here too — force lessons exempt.
    pub fn lessons_for_scope_opts(&self, path: &str, opts: &ScopeOptions) -> Result<Vec<Lesson>> {
        let now = chrono::Utc::now().timestamp();
        let mut matched: Vec<Lesson> = load_all_lessons(self)?
            .into_iter()
            .filter(|l| l.force || !l.quarantined)
            .filter(|l| l.force || scope_matches(&l.scope_glob, path))
            .filter(|l| l.force || opts.include_probation || !l.probation)
            .collect();
        matched.sort_by(|a, b| {
            b.rank_score(now)
                .partial_cmp(&a.rank_score(now))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.injections.cmp(&a.injections))
                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        if opts.limit > 0 {
            matched.truncate(opts.limit);
        }
        Ok(matched)
    }

    /// Every stored lesson (id order), after the freshness check.
    /// The honest whole-store view behind counters and audits —
    /// unlike [`Self::lessons_for_scope`], no scope filter applies.
    pub fn all_lessons(&self) -> Result<Vec<Lesson>> {
        load_all_lessons(self)
    }

    /// Number of stored lessons in **all** scopes (T32 honest
    /// counter). `0` on an empty store.
    pub fn count_lessons(&self) -> Result<usize> {
        Ok(load_all_lessons(self)?.len())
    }

    /// Structure-scoped retrieval (T32): lessons whose `scope_glob`
    /// is a structure fingerprint (`fpws:`/`fpweb:`) or a subject
    /// scope (`subj:…`, see [`crate::subject`]) matching `probe`,
    /// ranked like [`Self::lessons_for_scope`] with one precision
    /// tier: lessons whose embedded fingerprint component equals
    /// an `fpws:` probe rank before subject-only matches.
    /// Non-structure lessons never match here (global-scope
    /// lessons included) — this query is the turn-start structure
    /// probe, kept separate so ordinary path queries keep their
    /// existing semantics. `force` lessons match any probe (pc24
    /// exemption); quarantined lessons are excluded (force
    /// exempt); probation lessons are included and flagged for
    /// the caller to gate.
    pub fn lessons_for_fingerprint(&self, probe: &str) -> Result<Vec<Lesson>> {
        fn fp_tier(lesson: &Lesson, probe: &str) -> u8 {
            if lesson.scope_glob == probe {
                return 0;
            }
            if let Some((_, Some(fp))) = crate::subject::parse_subject_scope(&lesson.scope_glob)
                && fp == probe
            {
                return 0;
            }
            1
        }
        let now = chrono::Utc::now().timestamp();
        let mut matched: Vec<Lesson> = load_all_lessons(self)?
            .into_iter()
            .filter(|l| l.force || !l.quarantined)
            .filter(|l| {
                l.force
                    || (crate::subject::is_structure_scope(&l.scope_glob)
                        && crate::subject::structure_scope_matches(&l.scope_glob, probe))
            })
            .collect();
        matched.sort_by(|a, b| {
            fp_tier(a, probe)
                .cmp(&fp_tier(b, probe))
                .then_with(|| {
                    b.rank_score(now)
                        .partial_cmp(&a.rank_score(now))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.injections.cmp(&a.injections))
                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                .then_with(|| a.id.cmp(&a.id))
        });
        Ok(matched)
    }

    /// Failure-triggered retrieval (Q6.6): lessons whose stored error
    /// signature matches the raw `signature` error string.
    ///
    /// Match rule (documented, deterministic): the query is normalized
    /// with the same pc12 [`normalize_error_string`] rule used on
    /// write, then
    /// 1. exact matches (identical normalized signatures) rank first;
    /// 2. near matches follow: Jaccard similarity over normalized
    ///    tokens ≥ [`LESSON_ERROR_NEAR_JACCARD`] (0.6), best overlap
    ///    first.
    ///
    /// Within a tier, higher [`Lesson::rank_score`] wins. Lessons
    /// without an error signature never match (unless `force`, pc24:
    /// a force lesson matches any non-empty query regardless of its
    /// stored signature — including having none — in tier 2, below
    /// exact and near matches; its signature, when it has one and
    /// matches, ranks in its match tier as usual). Scope/trigger are
    /// not filtered here (the caller combines this with scope and
    /// trigger policy), and an empty normalized query matches
    /// nothing — force lessons included. Quarantined lessons are
    /// excluded (Wave 4; force lessons exempt, as in scope retrieval).
    pub fn lessons_for_error(&self, signature: &str) -> Result<Vec<Lesson>> {
        let query = normalize_error_string(signature);
        let Some(query) = (!query.is_empty()).then_some(query) else {
            return Ok(Vec::new());
        };
        let now = chrono::Utc::now().timestamp();
        let query_tokens = error_tokens(&query);
        let mut hits: Vec<(u8, f64, Lesson)> = Vec::new();
        for lesson in load_all_lessons(self)? {
            if lesson.quarantined && !lesson.force {
                continue;
            }
            let Some(stored) = &lesson.error_signature else {
                if lesson.force {
                    hits.push((2, 0.0, lesson));
                }
                continue;
            };
            if *stored == query {
                hits.push((0, 1.0, lesson));
                continue;
            }
            let sim = jaccard(&error_tokens(stored), &query_tokens);
            if sim >= LESSON_ERROR_NEAR_JACCARD {
                hits.push((1, sim, lesson));
            } else if lesson.force {
                hits.push((2, 0.0, lesson));
            }
        }
        hits.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| {
                    b.2.rank_score(now)
                        .partial_cmp(&a.2.rank_score(now))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.2.id.cmp(&b.2.id))
        });
        Ok(hits.into_iter().map(|(_, _, lesson)| lesson).collect())
    }

    /// Record one injection outcome and update the attribution
    /// counters in a single transaction (SELECT + UPDATE under
    /// `BEGIN IMMEDIATE`, so concurrent writers cannot lose updates):
    ///
    /// - `injections += 1`, `last_used_at = now`;
    /// - `helpful += 1` iff `followed && task_passed`;
    /// - `harmful += 1` iff `followed && !task_passed` (an
    ///   injected-but-not-followed lesson is the control arm and
    ///   counts neither way — see module docs); the first verified
    ///   harmful on a `verified_outcome` lesson also sets
    ///   `quarantined = true` (Wave 4);
    /// - probation graduates when the new injection count reaches
    ///   [`LESSON_PROBATION_MIN_INJECTIONS`] (20) with
    ///   `helpful > harmful` and `helpful >= 1` (Wave 4).
    ///
    /// Returns the updated lesson. Unknown ids are an honest
    /// [`PrimeCortexError::NotFound`] and change nothing.
    ///
    /// LEARN-3: this boolean form is kept for existing callers and
    /// maps `false` to [`InjectionOutcome::Failed`] (a VERIFIED
    /// failure). Callers that merely lack verification evidence
    /// must use [`Self::record_injection_outcome`] with
    /// [`InjectionOutcome::Unknown`] so an unverified turn never
    /// reads as harmful.
    pub fn record_injection(
        &self,
        lesson_id: &str,
        followed: bool,
        task_passed: bool,
    ) -> Result<Lesson> {
        self.record_injection_outcome(
            lesson_id,
            followed,
            if task_passed {
                InjectionOutcome::Passed
            } else {
                InjectionOutcome::Failed
            },
        )
    }

    /// Record one injection outcome with a three-valued verdict
    /// (LEARN-3), in a single transaction:
    ///
    /// - `injections += 1`, `last_used_at = now` always;
    /// - `helpful += 1` iff `followed && outcome == Passed`;
    /// - `harmful += 1` (and quarantine on `verified_outcome`
    ///   lessons) iff `followed && outcome == Failed` — a verified
    ///   failure only;
    /// - `Unknown` (no verification evidence either way) touches
    ///   ONLY `injections`/`last_used_at`: no helpful, no harmful,
    ///   no quarantine;
    /// - probation graduation rule unchanged.
    ///
    /// Returns the updated lesson. Unknown ids are an honest
    /// [`PrimeCortexError::NotFound`] and change nothing.
    pub fn record_injection_outcome(
        &self,
        lesson_id: &str,
        followed: bool,
        outcome: InjectionOutcome,
    ) -> Result<Lesson> {
        let now = chrono::Utc::now().timestamp();
        write_tx(self.db_handle(), |tx| {
            let Some(bytes) = tx.get(T_LESSONS, &entry_key(lesson_id)).map_err(db_err)? else {
                return Err(PrimeCortexError::NotFound(format!(
                    "lesson not found: {lesson_id}"
                )));
            };
            let mut current: Lesson = serde_json::from_slice(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("lesson decode: {e}")))?;
            current.helpful += i64::from(followed && outcome == InjectionOutcome::Passed);
            current.harmful += i64::from(followed && outcome == InjectionOutcome::Failed);
            if followed
                && outcome == InjectionOutcome::Failed
                && (current.provenance.verified_outcome || current.provenance.agent_reported)
            {
                current.quarantined = true;
            }
            current.injections += 1;
            if current.probation
                && current.injections >= LESSON_PROBATION_MIN_INJECTIONS
                && current.helpful > current.harmful
                && current.helpful >= 1
            {
                current.probation = false;
            }
            current.last_used_at = now;
            tx.put_json(T_LESSONS, &entry_key(lesson_id), &current)
                .map_err(db_err)?;
            Ok(current)
        })
    }

    /// Frozen attribution read (Opus Runde 3 — `ReadOnly` store
    /// mode): fetch the lesson exactly as stored WITHOUT moving any
    /// counter, `last_used_at` or the probation flag. This is the
    /// honest frozen twin of [`MemoryStore::record_injection`]: under
    /// a frozen store a rendered lesson still "attributes" (the
    /// caller can see what WOULD have been recorded against the
    /// frozen counters), but the store stays byte-identical, so the
    /// turn-start snapshot hash still matches at turn end and
    /// probation never graduates mid-test. Unknown ids are the same
    /// honest [`PrimeCortexError::NotFound`] as `record_injection`.
    pub fn record_injection_frozen(&self, lesson_id: &str) -> Result<Lesson> {
        self.get_lesson(lesson_id)?
            .ok_or_else(|| PrimeCortexError::NotFound(format!("lesson not found: {lesson_id}")))
    }

    /// Record one shadow-evidence hit for a lesson (Wave 4): the core
    /// injection path calls this when a would-be injection of the
    /// lesson is logged as a shadow row (`store:shadow` holdout rows
    /// and probation-withheld shadow rows), best-effort like other
    /// learning writes. One transaction increments
    /// `shadow_eligible` by 1; a missing lesson id is a no-op (the
    /// shadow row was already logged against a since-deleted lesson —
    /// never an error on the injection path).
    pub fn record_lesson_shadow(&self, lesson_id: &str) -> Result<()> {
        write_tx(self.db_handle(), |tx| {
            let Some(bytes) = tx.get(T_LESSONS, &entry_key(lesson_id)).map_err(db_err)? else {
                return Ok(());
            };
            let mut current: Lesson = serde_json::from_slice(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("lesson decode: {e}")))?;
            current.shadow_eligible += 1;
            tx.put_json(T_LESSONS, &entry_key(lesson_id), &current)
                .map_err(db_err)?;
            Ok(())
        })
    }

    /// Deterministic snapshot hash of the whole lesson store:
    /// [`lesson_store_snapshot_hash`] over every stored lesson
    /// (loaded ordered by id, then hashed canonically — see that
    /// fn for the exact preimage). Equal stores hash equal across
    /// processes; any content/counter change flips the hash.
    pub fn lesson_store_snapshot_hash(&self) -> Result<String> {
        let lessons = load_all_lessons(self)?;
        Ok(lesson_store_snapshot_hash(&lessons))
    }

    /// Prune lessons by attribution / staleness at the current instant.
    /// See [`MemoryStore::prune_lessons_at`] for the rules.
    pub fn prune_lessons(&self) -> Result<usize> {
        self.prune_lessons_at(chrono::Utc::now().timestamp())
    }

    /// Prune lessons at the current instant (wraps
    /// [`MemoryStore::prune_lessons_at`] with `now`): negative-
    /// attribution lessons with enough evidence and never-injected
    /// lessons past `LESSON_TTL_SECS`, in one transaction.
    pub fn prune_lessons_now(&self) -> Result<usize> {
        self.prune_lessons()
    }

    /// Delete, in one transaction, every lesson that either
    /// - has negative attribution after enough evidence
    ///   (`injections >= LESSON_PRUNE_MIN_INJECTIONS` (10) and
    ///   `harmful > helpful`), or
    /// - was never injected and has been unused for
    ///   `LESSON_TTL_SECS` (90 days: `injections == 0` and
    ///   `last_used_at < now − TTL`).
    ///
    /// Lessons at exactly `helpful == harmful` are kept (only strictly
    /// negative attribution prunes), as are positive lessons at any
    /// injection count. Returns how many lessons were deleted.
    pub fn prune_lessons_at(&self, now: i64) -> Result<usize> {
        let cutoff = now - LESSON_TTL_SECS;
        write_tx(self.db_handle(), |tx| {
            let rows = tx.scan_prefix(T_LESSONS, b"").map_err(db_err)?;
            let mut removed = 0usize;
            for (key, bytes) in rows {
                let l: Lesson = serde_json::from_slice(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("lesson decode: {e}")))?;
                if (l.injections >= LESSON_PRUNE_MIN_INJECTIONS && l.harmful > l.helpful)
                    || (l.injections == 0 && l.last_used_at < cutoff)
                {
                    tx.delete(T_LESSONS, &key).map_err(db_err)?;
                    removed += 1;
                }
            }
            Ok(removed)
        })
    }
}

/// Outcome of the lesson specificity check (Opus Round 7 priority #3):
/// verifies that an auto-distilled lesson carries concrete, grounded
/// mechanism/artifact tokens instead of generic boilerplate prose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecificityVerdict {
    /// True iff the lesson passes the specificity gate.
    pub passed: bool,
    /// Concrete artifact/mechanism tokens found in the lesson text.
    pub grounded_tokens: Vec<String>,
    /// Short explanation when rejected (`"ok"` when passed).
    pub reason: String,
}

const BOILERPLATE_PHRASES: &[&str] = &[
    "[heuristic reflection]",
    "review the transcript",
    "repeat what worked",
    "avoid repeating the failing move",
    "read files carefully",
    "check the error carefully",
    "outcome was ",
];

/// Check whether a candidate lesson is concrete and mechanism-specific enough
/// to enter the production lesson store (prevents generic/inert prose from
/// consuming the 1.5k-token injection budget).
#[must_use]
pub fn check_lesson_specificity(
    text: &str,
    _scope_glob: &str,
    error_signature: Option<&str>,
) -> SpecificityVerdict {
    let trimmed = text.trim();
    if trimmed.chars().count() < 25 {
        return SpecificityVerdict {
            passed: false,
            grounded_tokens: Vec::new(),
            reason: "too_short (< 25 chars)".to_owned(),
        };
    }
    let lower = trimmed.to_ascii_lowercase();
    for phrase in BOILERPLATE_PHRASES {
        if lower.contains(phrase) {
            return SpecificityVerdict {
                passed: false,
                grounded_tokens: Vec::new(),
                reason: format!("boilerplate_phrase: {phrase}"),
            };
        }
    }

    let mut grounded: Vec<String> = Vec::new();
    for raw_tok in trimmed.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                ',' | ';' | '(' | ')' | '"' | '\'' | ':' | '.' | '!' | '?'
            )
        });
        if tok.is_empty() {
            continue;
        }
        let has_backtick = raw_tok.contains('`');
        let has_path_sep = tok.contains('/') && tok.len() >= 4;
        let has_ext = [
            ".rs", ".toml", ".json", ".yaml", ".yml", ".sql", ".txt", ".md", ".py", ".sh", ".ts",
            ".js",
        ]
        .iter()
        .any(|ext| tok.to_ascii_lowercase().ends_with(ext));
        let has_syntax_marker = tok.contains("#![")
            || tok.contains("cfg(")
            || tok.contains("::")
            || tok.starts_with("--")
            || (tok.starts_with('[') && tok.ends_with(']'))
            || tok.contains("= []");
        let is_cargo_or_err = tok == "cargo"
            || (tok.starts_with('E')
                && tok.len() == 5
                && tok[1..].bytes().all(|b| b.is_ascii_digit()))
            || tok.contains('_') && tok.len() >= 5;

        if has_backtick || has_path_sep || has_ext || has_syntax_marker || is_cargo_or_err {
            let clean = tok.trim_matches('`').to_owned();
            if !clean.is_empty() && !grounded.contains(&clean) {
                grounded.push(clean);
            }
        }
    }

    if let Some(sig) = error_signature
        && !sig.trim().is_empty()
        && grounded.is_empty()
    {
        // Even with an error signature, the lesson body itself must name a
        // concrete fix mechanism or file/command rather than generic prose.
        return SpecificityVerdict {
            passed: false,
            grounded_tokens: Vec::new(),
            reason: "no_concrete_mechanism_tokens".to_owned(),
        };
    }
    if grounded.is_empty() {
        return SpecificityVerdict {
            passed: false,
            grounded_tokens: Vec::new(),
            reason: "no_concrete_mechanism_tokens".to_owned(),
        };
    }

    SpecificityVerdict {
        passed: true,
        grounded_tokens: grounded,
        reason: "ok".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: i64 = 1_700_000_000;

    fn verified_provenance() -> LessonProvenance {
        LessonProvenance::verified("trace-1", "session-1", BASE)
    }

    fn lesson(text: &str, scope: &str) -> Lesson {
        // Wave 4 write gate: seed texts carry a concrete path token
        // (`crates/foo/bar.rs`) so they pass specificity; the empty-
        // text refusal test keeps its whitespace text untouched.
        let text = if text.trim().is_empty() {
            text.to_owned()
        } else {
            format!("{text} `crates/foo/bar.rs`")
        };
        let mut l = Lesson::new(text, verified_provenance());
        l.scope_glob = scope.to_owned();
        l
    }

    fn inject(store: &MemoryStore, id: &str, followed: bool, passed: bool, n: i64) {
        for _ in 0..n {
            store
                .record_injection(id, followed, passed)
                .expect("inject");
        }
    }

    #[test]
    fn upsert_without_verified_outcome_is_rejected() {
        let store = MemoryStore::in_memory().expect("store");
        let mut unverified = lesson("always run clippy first", "");
        unverified.provenance.verified_outcome = false;
        let err = store
            .upsert_lesson(&unverified)
            .expect_err("unverified provenance must be refused");
        assert!(
            matches!(err, PrimeCortexError::InvalidInput(_)),
            "expected InvalidInput, got {err:?}"
        );
        // Nothing was written.
        assert!(
            store
                .lessons_for_scope("src/main.rs")
                .expect("scope")
                .is_empty()
        );

        // Empty text is refused the same honest way.
        let mut empty = lesson("   ", "");
        empty.id = "lesson-empty".into();
        assert!(store.upsert_lesson(&empty).is_err());
        assert!(store.get_lesson("lesson-empty").expect("get").is_none());

        // The verified twin lands.
        let id = store
            .upsert_lesson(&lesson("always run clippy first", ""))
            .expect("verified lesson lands");
        assert!(!id.is_empty(), "store generated an id");
        assert!(store.get_lesson(&id).expect("get").is_some());
    }

    #[test]
    fn scope_ranking_puts_good_lesson_first() {
        let store = MemoryStore::in_memory().expect("store");
        let stamp = |l: &mut Lesson| {
            l.created_at = BASE;
            l.last_used_at = BASE;
            l.provenance.created_at = BASE;
        };
        let mut good = lesson("scoped good advice", "crates/foo/**");
        stamp(&mut good);
        let good_id = store.upsert_lesson(&good).expect("good");
        let mut bad = lesson("scoped bad advice", "crates/foo/**");
        stamp(&mut bad);
        let bad_id = store.upsert_lesson(&bad).expect("bad");
        let mut other = lesson("other crate advice", "crates/other/**");
        stamp(&mut other);
        let other_id = store.upsert_lesson(&other).expect("other");
        let mut global = lesson("global advice", "");
        stamp(&mut global);
        let global_id = store.upsert_lesson(&global).expect("global");
        let mut sql = lesson("sql migration advice", "*.sql");
        stamp(&mut sql);
        let sql_id = store.upsert_lesson(&sql).expect("sql");

        inject(&store, &good_id, true, true, 3); // helpful 3/3
        inject(&store, &bad_id, true, false, 3); // harmful 3/3

        let ranked = store
            .lessons_for_scope("crates/foo/bar.rs")
            .expect("scope query");
        let ids: Vec<&str> = ranked.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids[0], good_id, "good lesson ranks first: {ids:?}");
        // Wave 4: the bad lesson took 3 verified harmful attributions,
        // so it is quarantined on the first one and excluded from
        // retrieval (was: listed last before quarantine existed).
        let bad_row = store.get_lesson(&bad_id).expect("get bad").expect("row");
        assert!(bad_row.quarantined, "first verified harmful quarantines");
        assert!(
            !ids.contains(&bad_id.as_str()),
            "quarantined lesson excluded from scope results: {ids:?}"
        );
        assert!(
            ids.contains(&global_id.as_str()),
            "global lesson matches any path"
        );
        assert!(
            !ids.contains(&other_id.as_str()),
            "other-crate lesson out of scope"
        );
        assert!(
            !ids.contains(&sql_id.as_str()),
            "*.sql lesson must not match .rs"
        );

        let sql_hits = store
            .lessons_for_scope("a/b/migration.sql")
            .expect("sql scope");
        assert!(
            sql_hits.iter().any(|l| l.id == sql_id),
            "*.sql matches the file name at any depth"
        );
        assert!(!sql_hits.iter().any(|l| l.id == good_id));

        // Ranking math: attribution dominates the recency tie-break.
        let good_row = store.get_lesson(&good_id).expect("get good").expect("row");
        let bad_row = store.get_lesson(&bad_id).expect("get bad").expect("row");
        assert!((good_row.attribution_score() - 1.0).abs() < 1e-6);
        assert!((bad_row.attribution_score() + 1.0).abs() < 1e-6);
        assert!(good_row.rank_score(BASE) > bad_row.rank_score(BASE));
    }

    #[test]
    fn error_match_finds_only_the_matching_signature() {
        let store = MemoryStore::in_memory().expect("store");
        let mut enoent = lesson("create the missing handler file", "");
        enoent.trigger = LessonTrigger::OnFailure;
        enoent.error_signature = Some("ENOENT crates/foo.rs:42 missing handler".into());
        let enoent_id = store.upsert_lesson(&enoent).expect("enoent lesson");
        let mut mismatch = lesson("fix the mismatched types", "");
        mismatch.trigger = LessonTrigger::OnFailure;
        mismatch.error_signature =
            Some("type mismatch expected integer found string in assignment".into());
        let mismatch_id = store.upsert_lesson(&mismatch).expect("mismatch lesson");
        let plain_id = store
            .upsert_lesson(&lesson("no signature", ""))
            .expect("plain");

        // Stored signature is the pc12-normalized form.
        let stored = store.get_lesson(&enoent_id).expect("get").expect("row");
        assert_eq!(
            stored.error_signature.as_deref(),
            Some("enoent <path> missing handler")
        );

        // Exact after normalization: different path/line, same failure.
        let exact = store
            .lessons_for_error("ENOENT crates/bar.rs:99 missing handler")
            .expect("exact query");
        assert_eq!(exact.len(), 1, "only the matching lesson: {exact:?}");
        assert_eq!(exact[0].id, enoent_id);

        // Near match: subset wording, Jaccard 6/8 = 0.75 >= 0.6.
        let near = store
            .lessons_for_error("type mismatch expected integer found string")
            .expect("near query");
        assert_eq!(near.len(), 1);
        assert_eq!(near[0].id, mismatch_id);

        // Unrelated failure matches nothing — in particular not the
        // signature-less lesson.
        let none = store
            .lessons_for_error("permission denied when opening config file")
            .expect("unrelated query");
        assert!(
            none.is_empty(),
            "unrelated error must match nothing: {none:?}"
        );
        assert!(!none.iter().any(|l| l.id == plain_id));
    }

    #[test]
    fn counter_updates_are_exact_and_transactional() {
        let store = MemoryStore::in_memory().expect("store");
        let id = store
            .upsert_lesson(&lesson("counter lesson", ""))
            .expect("insert");

        let after = store
            .record_injection(&id, true, true)
            .expect("followed+passed");
        assert_eq!((after.helpful, after.harmful, after.injections), (1, 0, 1));

        let after = store
            .record_injection(&id, true, false)
            .expect("followed+failed");
        assert_eq!((after.helpful, after.harmful, after.injections), (1, 1, 2));

        // Control arm: injected but not followed counts neither way.
        let after = store
            .record_injection(&id, false, true)
            .expect("not followed, passed");
        assert_eq!((after.helpful, after.harmful, after.injections), (1, 1, 3));
        let after = store
            .record_injection(&id, false, false)
            .expect("not followed, failed");
        assert_eq!((after.helpful, after.harmful, after.injections), (1, 1, 4));

        // Unknown id: honest NotFound, and the existing row is untouched
        // (the failed call is all-or-nothing).
        let err = store
            .record_injection("lesson-does-not-exist", true, true)
            .expect_err("unknown lesson must error");
        assert!(matches!(err, PrimeCortexError::NotFound(_)), "got {err:?}");
        let row = store.get_lesson(&id).expect("get").expect("row");
        assert_eq!((row.helpful, row.harmful, row.injections), (1, 1, 4));
    }

    #[test]
    fn prune_removes_negative_after_min_injections_and_keeps_positive() {
        let store = MemoryStore::in_memory().expect("store");
        let bad_id = store
            .upsert_lesson(&lesson("harmful advice", ""))
            .expect("bad");
        inject(&store, &bad_id, true, false, 10); // harmful 10, injections 10
        let good_id = store
            .upsert_lesson(&lesson("helpful advice", ""))
            .expect("good");
        inject(&store, &good_id, true, true, 10); // helpful 10, injections 10
        let borderline_id = store
            .upsert_lesson(&lesson("not enough evidence yet", ""))
            .expect("borderline");
        inject(&store, &borderline_id, true, false, 9); // harmful 9 < n=10
        let tied_id = store
            .upsert_lesson(&lesson("perfectly average", ""))
            .expect("tied");
        inject(&store, &tied_id, true, true, 5);
        inject(&store, &tied_id, true, false, 5); // 5 vs 5 at n=10: not strictly negative

        let removed = store.prune_lessons_at(BASE).expect("prune");
        assert_eq!(removed, 1, "only the strictly negative, proven lesson goes");
        assert!(store.get_lesson(&bad_id).expect("get bad").is_none());
        assert!(store.get_lesson(&good_id).expect("get good").is_some());
        assert!(
            store
                .get_lesson(&borderline_id)
                .expect("get borderline")
                .is_some(),
            "below n=10 negative attribution is kept"
        );
        assert!(
            store.get_lesson(&tied_id).expect("get tied").is_some(),
            "harmful == helpful is not negative attribution"
        );
    }

    #[test]
    fn prune_removes_never_used_lessons_after_ttl() {
        let store = MemoryStore::in_memory().expect("store");
        let now = 1_800_000_000;
        let mut stale = lesson("never injected, ancient", "");
        stale.created_at = now - LESSON_TTL_SECS - 1;
        stale.last_used_at = stale.created_at;
        stale.provenance.created_at = stale.created_at;
        let stale_id = store.upsert_lesson(&stale).expect("stale");
        let mut fresh = lesson("never injected, fresh", "");
        fresh.created_at = now;
        fresh.last_used_at = now;
        fresh.provenance.created_at = now;
        let fresh_id = store.upsert_lesson(&fresh).expect("fresh");

        let removed = store.prune_lessons_at(now).expect("prune");
        assert_eq!(removed, 1);
        assert!(store.get_lesson(&stale_id).expect("get stale").is_none());
        assert!(store.get_lesson(&fresh_id).expect("get fresh").is_some());
    }

    #[test]
    fn probation_is_set_on_insert_and_graduates_on_proof() {
        let store = MemoryStore::in_memory().expect("store");
        // Even a caller passing probation=false gets a probation lesson:
        // probation is store-owned on insert.
        let mut candidate = lesson("probation candidate", "");
        candidate.probation = false;
        let id = store.upsert_lesson(&candidate).expect("insert");
        let row = store.get_lesson(&id).expect("get").expect("row");
        assert!(row.probation, "new lessons start on probation");
        assert_eq!((row.helpful, row.harmful, row.injections), (0, 0, 0));

        // Caller-side probation gate: excluded when probation off.
        let gated = store
            .lessons_for_scope_opts(
                "anything.rs",
                &ScopeOptions {
                    include_probation: false,
                    limit: 0,
                },
            )
            .expect("gated scope");
        assert!(
            gated.is_empty(),
            "probation lesson filtered out by caller gate"
        );

        // Wave 4 graduation threshold is 20 injections (was 10):
        // at 19 helpful injections the lesson is still on probation.
        inject(&store, &id, true, true, 19);
        let row = store.get_lesson(&id).expect("get").expect("row");
        assert!(
            row.probation,
            "still on probation below the 20-injection proof threshold"
        );
        let after = store
            .record_injection(&id, true, true)
            .expect("20th injection");
        assert!(
            !after.probation,
            "graduates at n=20 with helpful > harmful and helpful >= 1"
        );
        assert_eq!((after.helpful, after.injections), (20, 20));

        // Replace preserves counters and the graduated flag: editing the
        // text cannot reset the track record.
        let mut edit = lesson("probation candidate, revised", "");
        edit.id = id.clone();
        store.upsert_lesson(&edit).expect("replace");
        let row = store.get_lesson(&id).expect("get").expect("row");
        assert_eq!(row.text, "probation candidate, revised `crates/foo/bar.rs`");
        assert_eq!((row.helpful, row.harmful, row.injections), (20, 0, 20));
        assert!(
            !row.probation,
            "replace must not re-probation a proven lesson"
        );
    }

    #[test]
    fn lesson_store_mode_env_spelling_and_permissions() {
        use LessonStoreMode::*;
        assert_eq!(LessonStoreMode::from_env_value(None), None);
        assert_eq!(LessonStoreMode::from_env_value(Some("")), None);
        assert_eq!(LessonStoreMode::from_env_value(Some("bogus")), None);
        assert_eq!(LessonStoreMode::from_env_value(Some("off")), Some(Off));
        assert_eq!(LessonStoreMode::from_env_value(Some(" OFF ")), Some(Off));
        assert_eq!(
            LessonStoreMode::from_env_value(Some("readonly")),
            Some(ReadOnly)
        );
        assert_eq!(
            LessonStoreMode::from_env_value(Some("read-only")),
            Some(ReadOnly)
        );
        assert_eq!(
            LessonStoreMode::from_env_value(Some("Read_Only")),
            Some(ReadOnly)
        );
        assert_eq!(
            LessonStoreMode::from_env_value(Some("readwrite")),
            Some(ReadWrite)
        );
        assert_eq!(
            LessonStoreMode::from_env_value(Some("read-write")),
            Some(ReadWrite)
        );
        assert_eq!(Off.as_str(), "off");
        assert_eq!(ReadOnly.as_str(), "readonly");
        assert_eq!(ReadWrite.as_str(), "readwrite");
        assert_eq!(LessonStoreMode::default(), ReadWrite);
        // Permission matrix: injection (off never), writes and
        // attribution (only the default arm).
        assert!(!Off.allows_injection());
        assert!(ReadOnly.allows_injection());
        assert!(ReadWrite.allows_injection());
        assert!(Holdout.allows_injection(), "holdout retrieval runs");
        assert!(!Off.allows_writes() && !ReadOnly.allows_writes());
        assert!(ReadWrite.allows_writes());
        assert!(Holdout.allows_writes(), "holdout writes continue");
        assert!(!Off.allows_attribution() && !ReadOnly.allows_attribution());
        assert!(ReadWrite.allows_attribution());
        assert!(!Holdout.allows_attribution(), "holdout renders nothing");
        assert!(ReadOnly.is_frozen());
        assert!(!Off.is_frozen() && !ReadWrite.is_frozen());
        assert!(!Holdout.is_frozen());
        assert!(Holdout.is_holdout() && !Off.is_holdout() && !ReadOnly.is_holdout());
        assert!(!ReadWrite.is_holdout());
    }

    #[test]
    fn snapshot_hash_stable_for_same_data_and_changes_with_counters() {
        let store = MemoryStore::in_memory().expect("store");
        let mut a = lesson("alpha advice", "");
        a.id = "lesson-a".into();
        let mut b = lesson("beta advice", "crates/foo/**");
        b.id = "lesson-b".into();
        store.upsert_lesson(&a).expect("a");
        store.upsert_lesson(&b).expect("b");

        let first = store.lesson_store_snapshot_hash().expect("snapshot");
        let second = store.lesson_store_snapshot_hash().expect("snapshot again");
        assert_eq!(first, second, "same data -> same snapshot hash");
        assert_eq!(first.len(), 64, "sha256 hex");

        // The free fn sorts by id: input order must not matter.
        let rows = store
            .lessons_for_scope("crates/foo/x.rs")
            .expect("scope rows");
        let fwd = lesson_store_snapshot_hash(&rows);
        let mut rev = rows.clone();
        rev.reverse();
        assert_eq!(fwd, lesson_store_snapshot_hash(&rev));

        // A counter move (real attribution) flips the snapshot.
        store
            .record_injection("lesson-a", true, true)
            .expect("inject");
        let after_counter = store.lesson_store_snapshot_hash().expect("snapshot");
        assert_ne!(first, after_counter, "counter change -> new snapshot");

        // A content edit (same id, counters preserved) flips it too.
        let mut edited = lesson("alpha advice, revised", "");
        edited.id = "lesson-a".into();
        store.upsert_lesson(&edited).expect("edit");
        let after_edit = store.lesson_store_snapshot_hash().expect("snapshot");
        assert_ne!(after_counter, after_edit, "content edit -> new snapshot");

        // Empty store: fixed canonical empty-list hash, stable.
        let empty = MemoryStore::in_memory().expect("empty store");
        assert_eq!(
            empty.lesson_store_snapshot_hash().expect("empty snapshot"),
            lesson_store_snapshot_hash(&[])
        );
    }

    #[test]
    fn frozen_attribution_read_never_moves_counters() {
        let store = MemoryStore::in_memory().expect("store");
        let id = store
            .upsert_lesson(&lesson("frozen advice", ""))
            .expect("insert");
        let before = store.lesson_store_snapshot_hash().expect("snapshot");
        for _ in 0..12 {
            let row = store.record_injection_frozen(&id).expect("frozen read");
            assert_eq!((row.helpful, row.harmful, row.injections), (0, 0, 0));
            assert!(row.probation, "frozen reads never graduate probation");
        }
        let after = store.lesson_store_snapshot_hash().expect("snapshot");
        assert_eq!(before, after, "frozen store stays byte-identical");
        let err = store
            .record_injection_frozen("lesson-does-not-exist")
            .expect_err("unknown id must error like record_injection");
        assert!(matches!(err, PrimeCortexError::NotFound(_)), "got {err:?}");
    }

    #[test]
    fn scope_glob_matching_rules() {
        assert!(scope_matches("", "crates/foo/bar.rs"));
        assert!(scope_matches("crates/foo/**", "crates/foo/bar.rs"));
        assert!(scope_matches("crates/foo/**", "crates/foo/deep/nested.rs"));
        assert!(scope_matches("crates/foo/**", "crates/foo"));
        assert!(!scope_matches("crates/foo/**", "crates/foobar.rs"));
        assert!(!scope_matches("crates/foo/**", "crates/other/bar.rs"));
        assert!(scope_matches("*.sql", "migration.sql"));
        assert!(scope_matches("*.sql", "db/migrations/001.sql"));
        assert!(!scope_matches("*.sql", "db/migrations/001.rs"));
        assert!(scope_matches("**/*.sql", "001.sql"));
        assert!(scope_matches("**/*.sql", "a/b/001.sql"));
        assert!(scope_matches("crates/*/lib.rs", "crates/foo/lib.rs"));
        assert!(!scope_matches("crates/*/lib.rs", "crates/foo/bar/lib.rs"));
        assert!(scope_matches("crates\\foo\\**", "crates/foo/bar.rs"));
        assert!(scope_matches("./crates/foo/**", "crates/foo/bar.rs"));
    }

    #[test]
    fn force_bypasses_scope_and_probation_but_limit_still_caps() {
        let store = MemoryStore::in_memory().expect("store");
        let mut forced = lesson("foreign forced advice", "*.sql");
        forced.force = true;
        let forced_id = store.upsert_lesson(&forced).expect("forced");
        let mut forced2 = lesson("second foreign forced advice", "*.md");
        forced2.force = true;
        let forced2_id = store.upsert_lesson(&forced2).expect("forced2");
        let plain_id = store
            .upsert_lesson(&lesson("foreign plain advice", "*.sql"))
            .expect("plain");

        // Scope mismatch: a `.rs` path matches neither `*.sql` nor
        // `*.md`, yet both force lessons come back; the plain twin
        // stays filtered out exactly as before pc24.
        let hits = store
            .lessons_for_scope("crates/foo/bar.rs")
            .expect("scope query");
        let ids: Vec<&str> = hits.iter().map(|l| l.id.as_str()).collect();
        assert!(ids.contains(&forced_id.as_str()), "force sql: {ids:?}");
        assert!(ids.contains(&forced2_id.as_str()), "force md: {ids:?}");
        assert!(
            !ids.contains(&plain_id.as_str()),
            "plain stays out: {ids:?}"
        );

        // Probation: every inserted lesson is on probation; with
        // probation excluded the plain lesson is gated twice over
        // (scope + probation) while force lessons still return.
        let gated = store
            .lessons_for_scope_opts(
                "crates/foo/bar.rs",
                &ScopeOptions {
                    include_probation: false,
                    limit: 0,
                },
            )
            .expect("gated query");
        let gated_ids: Vec<&str> = gated.iter().map(|l| l.id.as_str()).collect();
        assert!(
            gated_ids.contains(&forced_id.as_str()),
            "force bypasses probation gate: {gated_ids:?}"
        );
        assert!(!gated_ids.contains(&plain_id.as_str()));

        // The result limit still caps force lessons after ranking.
        let limited = store
            .lessons_for_scope_opts(
                "crates/foo/bar.rs",
                &ScopeOptions {
                    include_probation: true,
                    limit: 1,
                },
            )
            .expect("limited query");
        assert_eq!(limited.len(), 1, "limit caps force lessons too");
    }

    #[test]
    fn force_matches_any_error_query_below_match_tiers() {
        let store = MemoryStore::in_memory().expect("store");
        let mut exact = lesson("exact signature advice", "");
        exact.trigger = LessonTrigger::OnFailure;
        exact.error_signature = Some("disk full while writing cache file".into());
        let exact_id = store.upsert_lesson(&exact).expect("exact");
        let mut forced_nosig = lesson("forced without signature", "");
        forced_nosig.force = true;
        let forced_nosig_id = store.upsert_lesson(&forced_nosig).expect("forced nosig");
        let mut forced_wrong = lesson("forced wrong signature", "");
        forced_wrong.trigger = LessonTrigger::OnFailure;
        forced_wrong.error_signature = Some("totally unrelated failure token".into());
        forced_wrong.force = true;
        let forced_wrong_id = store.upsert_lesson(&forced_wrong).expect("forced wrong");
        let plain_id = store
            .upsert_lesson(&lesson("plain without signature", ""))
            .expect("plain");

        let hits = store
            .lessons_for_error("disk full while writing cache file")
            .expect("error query");
        let ids: Vec<&str> = hits.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids[0], exact_id, "exact tier first: {ids:?}");
        assert!(
            ids.contains(&forced_nosig_id.as_str()),
            "force without signature matches any query: {ids:?}"
        );
        assert!(
            ids.contains(&forced_wrong_id.as_str()),
            "force with mismatched signature matches any query: {ids:?}"
        );
        assert!(
            !ids.contains(&plain_id.as_str()),
            "plain stays out: {ids:?}"
        );

        // An empty normalized query still matches nothing — force
        // included (no failure, no error injection event).
        let none = store.lessons_for_error("   ").expect("empty query");
        assert!(none.is_empty(), "empty query matches nothing: {none:?}");
    }

    #[test]
    fn force_serde_default_persistence_and_snapshot_sensitivity() {
        // Pre-pc24 serialized lessons (no `force` key) deserialize
        // as force=false; the flag round-trips when present.
        let plain = lesson("serde advice", "");
        assert!(!plain.force, "Lesson::new defaults force=false");
        let mut value = serde_json::to_value(&plain).expect("serialize");
        value
            .as_object_mut()
            .expect("object")
            .remove("force")
            .expect("force key present before removal");
        let back: Lesson = serde_json::from_value(value).expect("old JSON parses");
        assert!(!back.force, "missing force key -> false");

        let store = MemoryStore::in_memory().expect("store");
        let mut forced = lesson("persisted force advice", "");
        forced.force = true;
        let id = store.upsert_lesson(&forced).expect("insert");
        let row = store.get_lesson(&id).expect("get").expect("row");
        assert!(row.force, "force persisted on insert");
        assert!(row.probation, "insert still starts on probation");
        let back: Lesson = serde_json::from_value(serde_json::to_value(&row).expect("serialize"))
            .expect("roundtrip");
        assert!(back.force, "force=true round-trips through serde");

        // Replace persists the caller's force value (and preserves
        // counters/probation like every other content edit).
        inject(&store, &id, true, true, 1);
        let mut edit = lesson("persisted force advice, revised", "");
        edit.id = id.clone();
        store.upsert_lesson(&edit).expect("replace unforced");
        let row = store.get_lesson(&id).expect("get replaced").expect("row");
        assert!(!row.force, "replace persists force=false");
        assert_eq!(row.injections, 1, "counters preserved across replace");

        let mut flipped = lesson("persisted force advice, revised", "");
        flipped.id = id.clone();
        flipped.force = true;
        store.upsert_lesson(&flipped).expect("replace forced");
        let row = store.get_lesson(&id).expect("get flipped").expect("row");
        assert!(row.force);
        // Identical in every other field: flipping only `force`
        // moves the snapshot hash — arms stay distinguishable.
        let mut unforced = row.clone();
        unforced.force = false;
        assert_ne!(
            lesson_store_snapshot_hash(&[row]),
            lesson_store_snapshot_hash(&[unforced]),
            "force flips snapshot hash"
        );
    }

    #[test]
    fn legacy_lessons_without_force_key_default_false_on_open() {
        let dir = std::env::temp_dir().join(format!("pc-lessons-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let path = dir.join("memory.db");
        // A pre-force-era state file: the lesson JSON carries no
        // `force` key at all (hand-built, like an old writer left it).
        let mut value = serde_json::to_value(lesson("legacy advice", "")).expect("serialize");
        value
            .as_object_mut()
            .expect("object")
            .remove("force")
            .expect("force key present before removal");
        let mut legacy: Lesson = serde_json::from_value(value).expect("old JSON parses");
        assert!(!legacy.force, "missing force key -> false");
        // Keep the fixture inside the TTL window: open-time pruning
        // must not eat a just-migrated lesson (this test pins the
        // serde default, not retention).
        legacy.last_used_at = chrono::Utc::now().timestamp();
        let state = crate::store::state::MemoryDbState {
            lessons: [("lesson-old".to_owned(), legacy)].into_iter().collect(),
            ..Default::default()
        };
        let mut bytes = b"PCMEM01\n".to_vec();
        bytes.extend_from_slice(&serde_json::to_vec(&state).expect("state"));
        std::fs::write(&path, &bytes).expect("write state file");
        let store = MemoryStore::open(&path).expect("open legacy file");
        let row = store
            .get_lesson("lesson-old")
            .expect("get legacy")
            .expect("legacy row survives");
        assert!(!row.force, "legacy row reads force=false via serde default");
        let hits = store.lessons_for_scope("anything.rs").expect("scope query");
        assert_eq!(hits.len(), 1, "legacy lesson retrievable: {hits:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sub_trajectory_lesson_writes_without_verified_outcome() {
        let store = MemoryStore::in_memory().expect("store");
        let mut sub = Lesson::new(
            "after exit 1 from cargo test, run fs.write on the fixed path and rerun",
            LessonProvenance::sub_trajectory("t-sub", "s-sub", BASE),
        );
        sub.scope_glob = "subtraj/**".to_owned();
        sub.trigger = LessonTrigger::OnFailure;
        sub.error_signature = Some("check failed: subtraj state broken".to_owned());
        let id = store
            .upsert_lesson(&sub)
            .expect("sub-trajectory provenance admits the write");
        let stored = store.get_lesson(&id).expect("get").expect("stored");
        assert!(stored.provenance.sub_trajectory, "flag persisted");
        assert!(
            !stored.provenance.verified_outcome,
            "whole-episode gate unchanged: verified_outcome stays false"
        );
        assert_eq!(stored.trigger, LessonTrigger::OnFailure);
        assert_eq!(
            stored.error_signature.as_deref(),
            Some("check failed subtraj state broken")
        );
        // The whole-episode twin: verified_sub must not upgrade.
        let mut plain = Lesson::new(
            "plain unverified text",
            LessonProvenance::sub_trajectory("t", "s", BASE),
        );
        plain.provenance.sub_trajectory = false;
        assert!(
            store.upsert_lesson(&plain).is_err(),
            "neither flag -> still rejected"
        );
        // Retry through the public helper: verified_outcome false.
        let via_helper = Lesson::new(
            "helper sub lesson",
            LessonProvenance::sub_trajectory("t2", "s2", BASE),
        );
        assert!(!via_helper.provenance.verified_outcome);
        assert!(via_helper.provenance.sub_trajectory);
    }

    #[test]
    fn legacy_lessons_without_sub_trajectory_key_default_false_on_open() {
        let dir = std::env::temp_dir().join(format!("pc27-legacy-subtraj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let path = dir.join("memory.db");
        // Pre-pc27 writer: provenance JSON without `sub_trajectory`.
        let mut legacy = lesson("legacy advice", "");
        legacy.id = "lesson-old27".into();
        let mut value = serde_json::to_value(&legacy).expect("serialize");
        value
            .as_object_mut()
            .expect("object")
            .get_mut("provenance")
            .expect("provenance object")
            .as_object_mut()
            .expect("provenance object")
            .remove("sub_trajectory")
            .expect("sub_trajectory key present before removal");
        let mut legacy: Lesson = serde_json::from_value(value).expect("old JSON parses");
        assert!(!legacy.provenance.sub_trajectory);
        legacy.last_used_at = chrono::Utc::now().timestamp();
        let state = crate::store::state::MemoryDbState {
            lessons: [("lesson-old27".to_owned(), legacy)].into_iter().collect(),
            ..Default::default()
        };
        let mut bytes = b"PCMEM01\n".to_vec();
        bytes.extend_from_slice(&serde_json::to_vec(&state).expect("state"));
        std::fs::write(&path, &bytes).expect("write state file");
        let store = MemoryStore::open(&path).expect("open legacy file");
        let row = store
            .get_lesson("lesson-old27")
            .expect("get legacy")
            .expect("legacy row survives");
        assert!(
            !row.provenance.sub_trajectory,
            "legacy row reads sub_trajectory=false via serde default"
        );
        assert!(row.provenance.verified_outcome);
        // And a new sub-trajectory row round-trips through the store.
        let mut sub = Lesson::new(
            "migrated sub lesson verified via `crates/foo/bar.rs` check run",
            LessonProvenance::sub_trajectory("t3", "s3", BASE),
        );
        sub.scope_glob = "x/**".to_owned();
        let id = store.upsert_lesson(&sub).expect("sub write");
        let back = store.get_lesson(&id).expect("get").expect("round-trip");
        assert!(back.provenance.sub_trajectory);
        assert!(!back.provenance.verified_outcome);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn specificity_gate_rejects_boilerplate_and_accepts_grounded_rules() {
        let bad1 = check_lesson_specificity(
            "[heuristic reflection] costly success; distil what worked.",
            "",
            None,
        );
        assert!(!bad1.passed, "{bad1:?}");
        let bad2 = check_lesson_specificity(
            "Make sure to read the files carefully and check tests next time.",
            "",
            None,
        );
        assert!(!bad2.passed, "{bad2:?}");
        let good = check_lesson_specificity(
            "Gate integration test files with `#![cfg(feature = \"net-probes\")]` and declare `net-probes = []` under `[features]` in `Cargo.toml`.",
            "tests/**",
            None,
        );
        assert!(good.passed, "{good:?}");
        assert!(!good.grounded_tokens.is_empty());
    }

    #[test]
    fn write_gate_refuses_nonspecific_lessons_and_force_stays_exempt() {
        // Wave 4 item 1: store-side specificity gate (proven against
        // pre-change code — see tests/learning_v2.rs twin).
        let store = MemoryStore::in_memory().expect("store");
        let generic = Lesson::new(
            "Outcome was success; review the transcript and repeat the successful move carefully.",
            verified_provenance(),
        );
        let err = store
            .upsert_lesson(&generic)
            .expect_err("boilerplate lesson must be refused at the write gate");
        assert!(
            matches!(err, PrimeCortexError::InvalidInput(_)),
            "expected InvalidInput, got {err:?}"
        );
        assert!(
            err.to_string().contains("boilerplate_phrase"),
            "refusal names the verdict reason: {err}"
        );
        let vague = Lesson::new(
            "Make sure to read the files carefully and check the tests next time.",
            verified_provenance(),
        );
        let err = store
            .upsert_lesson(&vague)
            .expect_err("mechanism-free lesson must be refused");
        assert!(
            err.to_string().contains("no_concrete_mechanism_tokens"),
            "refusal names the verdict reason: {err}"
        );
        assert!(
            store
                .lessons_for_scope("anything.rs")
                .expect("scope")
                .is_empty(),
            "refused lessons never enter the store"
        );
        // Force twin: placebo/oracle seeding paths stay exempt.
        let mut forced = generic.clone();
        forced.force = true;
        let forced_id = store.upsert_lesson(&forced).expect("force exempt");
        assert!(store.get_lesson(&forced_id).expect("get").is_some());
        // A concrete mechanism lesson passes without force.
        let specific = Lesson::new(
            "Gate tests with `#![cfg(feature = \"net-probes\")]` and declare `net-probes = []` under `[features]` in `Cargo.toml`.",
            verified_provenance(),
        );
        assert!(store.upsert_lesson(&specific).is_ok(), "specific passes");
    }

    #[test]
    fn quarantine_on_first_verified_harmful_and_force_exempt_from_exclusion() {
        // Wave 4 item 5a (proven against pre-change code — see
        // tests/learning_v2.rs twin): one followed+failed attribution
        // quarantines a verified_outcome lesson and removes it from
        // both retrieval paths; force lessons exempt.
        let store = MemoryStore::in_memory().expect("store");
        let mut victim = lesson("quarantine victim advice", "");
        victim.trigger = LessonTrigger::OnFailure;
        victim.error_signature = Some("disk full while writing cache file".into());
        let victim_id = store.upsert_lesson(&victim).expect("insert victim");
        assert!(
            store
                .lessons_for_error("disk full while writing cache file")
                .expect("error query")
                .iter()
                .any(|l| l.id == victim_id),
            "victim retrievable before harm"
        );
        let after = store
            .record_injection(&victim_id, true, false)
            .expect("first verified harmful");
        assert!(after.quarantined, "first verified harmful quarantines");
        assert_eq!(after.harmful, 1);
        assert!(
            store
                .lessons_for_scope("anything.rs")
                .expect("scope")
                .iter()
                .all(|l| l.id != victim_id),
            "quarantined excluded from scope retrieval"
        );
        assert!(
            store
                .lessons_for_error("disk full while writing cache file")
                .expect("error query")
                .iter()
                .all(|l| l.id != victim_id),
            "quarantined excluded from error retrieval"
        );
        // Force twin: quarantined flag sets, but retrieval exempts it.
        let mut forced = lesson("quarantine forced advice", "*.sql");
        forced.force = true;
        let forced_id = store.upsert_lesson(&forced).expect("insert forced");
        store
            .record_injection(&forced_id, true, false)
            .expect("force harmful");
        let forced_row = store.get_lesson(&forced_id).expect("get").expect("row");
        assert!(forced_row.quarantined, "flag sets on force lessons too");
        assert!(
            store
                .lessons_for_scope("x.rs")
                .expect("scope")
                .iter()
                .any(|l| l.id == forced_id),
            "force lesson exempt from quarantine exclusion"
        );
        // Sub-trajectory lessons (verified_outcome = false) never
        // quarantine: the rule names verified_outcome lessons only.
        let mut sub = Lesson::new(
            "subtraj lesson verified via `crates/foo/bar.rs` check run",
            LessonProvenance::sub_trajectory("t-q", "s-q", BASE),
        );
        sub.scope_glob = String::new();
        let sub_id = store.upsert_lesson(&sub).expect("insert sub");
        let sub_after = store
            .record_injection(&sub_id, true, false)
            .expect("sub harmful");
        assert!(
            !sub_after.quarantined,
            "sub_trajectory provenance does not quarantine"
        );
    }

    // LEARN-3: an UNVERIFIED turn outcome is neutral evidence — a
    // followed lesson on a turn with no verification signal at all
    // must not accrue `harmful` and must never quarantine. Only a
    // verified failure (explicit checker failure) harms.
    #[test]
    fn unknown_outcome_is_neutral_never_harmful_or_quarantine() {
        let store = MemoryStore::in_memory().expect("store");
        let id = store
            .upsert_lesson(&lesson("neutral outcome advice", ""))
            .expect("insert");
        for _ in 0..3 {
            let row = store
                .record_injection_outcome(&id, true, InjectionOutcome::Unknown)
                .expect("unknown attribution");
            assert_eq!(row.harmful, 0, "unknown outcome never counts harmful");
            assert_eq!(row.helpful, 0, "unknown outcome never counts helpful");
            assert!(!row.quarantined, "unknown outcome never quarantines");
        }
        let row = store.get_lesson(&id).expect("get").expect("row");
        assert_eq!(row.injections, 3, "unknown still records the injection");
        assert!(
            store
                .lessons_for_scope("anything.rs")
                .expect("scope")
                .iter()
                .any(|l| l.id == id),
            "lesson stays retrievable after unverified turns"
        );
        // Verified failure still harms + quarantines (pin via new API).
        let failed = store
            .record_injection_outcome(&id, true, InjectionOutcome::Failed)
            .expect("verified failure attribution");
        assert_eq!(failed.harmful, 1);
        assert!(failed.quarantined, "verified failure quarantines");
        // Verified pass still helps (fresh lesson, no quarantine).
        let id2 = store
            .upsert_lesson(&lesson("verified pass advice", ""))
            .expect("insert 2");
        let passed = store
            .record_injection_outcome(&id2, true, InjectionOutcome::Passed)
            .expect("verified pass attribution");
        assert_eq!(passed.helpful, 1);
        assert!(!passed.quarantined);
    }

    // LEARN-13 (partial): the automatic open-time prune also drops
    // negative-attribution lessons (the manual `prune_lessons_at`
    // rule), not only never-injected TTL rows.
    #[test]
    fn open_prune_drops_negative_attribution_lessons() {
        let store = MemoryStore::in_memory().expect("store");
        let id = store
            .upsert_lesson(&lesson("negative attribution lesson", ""))
            .expect("insert");
        for _ in 0..LESSON_PRUNE_MIN_INJECTIONS {
            store
                .record_injection_outcome(&id, true, InjectionOutcome::Failed)
                .expect("harmful attribution");
        }
        let bad = store.get_lesson(&id).expect("get").expect("row");
        assert!(bad.harmful > bad.helpful && bad.injections >= LESSON_PRUNE_MIN_INJECTIONS);
        let pruned = store.prune_expired_lessons_on_open().expect("open prune");
        assert!(pruned >= 1, "negative-attribution lesson pruned on open");
        assert!(
            store.get_lesson(&id).expect("get").is_none(),
            "pruned lesson is gone"
        );
    }

    #[test]
    fn graduation_requires_helpful_at_twenty_injections() {
        // Wave 4 item 5b: 20 injections with helpful == 0 (all
        // not-followed control arm) must NOT graduate.
        let store = MemoryStore::in_memory().expect("store");
        let id = store
            .upsert_lesson(&lesson("control arm lesson", ""))
            .expect("insert");
        inject(&store, &id, false, true, 20);
        let row = store.get_lesson(&id).expect("get").expect("row");
        assert_eq!((row.helpful, row.harmful, row.injections), (0, 0, 20));
        assert!(row.probation, "helpful >= 1 is required to graduate");
    }

    #[test]
    fn shadow_counter_increments_roundtrips_and_survives_replace() {
        // Wave 4 item 5c: record_lesson_shadow increments one tx at a
        // time; a missing id is a no-op; the counter round-trips
        // through serde and is preserved on replace (store-owned).
        let store = MemoryStore::in_memory().expect("store");
        let id = store
            .upsert_lesson(&lesson("shadow evidence lesson", ""))
            .expect("insert");
        store.record_lesson_shadow(&id).expect("shadow 1");
        store.record_lesson_shadow(&id).expect("shadow 2");
        store
            .record_lesson_shadow("lesson-does-not-exist")
            .expect("missing id is a no-op");
        let row = store.get_lesson(&id).expect("get").expect("row");
        assert_eq!(row.shadow_eligible, 2);
        let back: Lesson =
            serde_json::from_value(serde_json::to_value(&row).expect("ser")).expect("roundtrip");
        assert_eq!(back.shadow_eligible, 2, "counter round-trips serde");
        let mut edit = lesson("shadow evidence lesson, revised", "");
        edit.id = id.clone();
        store.upsert_lesson(&edit).expect("replace");
        let row = store.get_lesson(&id).expect("get replaced").expect("row");
        assert_eq!(row.shadow_eligible, 2, "replace preserves shadow counter");
        // Quarantined rides the snapshot hash next to probation.
        let mut flipped = row.clone();
        flipped.quarantined = true;
        assert_ne!(
            lesson_store_snapshot_hash(&[row]),
            lesson_store_snapshot_hash(&[flipped]),
            "quarantined flips snapshot hash"
        );
    }
}
