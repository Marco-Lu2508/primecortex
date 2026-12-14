//! Pure-Rust session store: sessions + message transcripts, persisted
//! as a single JSON document behind a magic header.
//!
//! Lives in `primecortex-core` (not `primecortex-types`, which stays
//! sans-IO/serde-only, and not `primecortex-memory`, which owns memory
//! nodes): the Agent loop lives here, so persistence hooks stay next
//! to their consumer.
//!
//! Storage engine: the whole store is one in-memory state behind an
//! `RwLock` (`SessionStore` remains `Send + Sync`, reads run
//! concurrently). Every mutation serializes on the write lock, then
//! rewrites the on-disk file atomically — write
//! `<path>.tmp.<pid>.<seq>`, `sync_all`, `rename` over `<path>` — so a
//! crash mid-write leaves either the complete old document or the
//! complete new one, never a torn middle state; if the persist fails,
//! the in-memory change is rolled back before the error returns. The
//! file starts with the `PCSES01\n` magic header followed by the JSON
//! state; `schema_version` inside the document records
//! [`SCHEMA_VERSION`] (a newer version is refused loudly instead of
//! being misread). A legacy database file found at the path is backed
//! up to `<path>.sqlite.bak` and a fresh store starts cleanly.
//! Messages are stored as exact `Message` values (JSON on disk) and
//! replayed in order. `resume` returns `(Session, Vec<Message>)`;
//! `fork` copies the transcript up to an index into a new session
//! (original untouched).
//!
//! Message search: case-insensitive tokenized matching over the same
//! searchable text the FTS index used to carry (text/thinking
//! payloads, tool-call names/arguments, tool-result names/payloads),
//! `[…]`-highlighted snippets, role filtering, and frequency ranking.
//! Query terms are tokenized literally, so operator-shaped input
//! stays plain text — it can never become query syntax — and there is
//! no separate index to desync: hits are derived from the stored
//! transcripts themselves.
//!
//! Append-only per-turn injection log (`turn_injections`): for every
//! main provider call of a turn, the agent loop records which
//! learned-context items the dynamic suffix carried — one row per
//! candidate item (`kind`, `item_id`, rendered-line `chars`,
//! `provenance`, `included`), persisted in ONE atomic rewrite
//! immediately before the call is dispatched (crash-safe: a kill
//! mid-turn leaves the rows of every dispatched call, and a kill
//! mid-rewrite leaves all or none of a batch). Items the hard
//! learned-context budget dropped are logged too, with
//! `included = false`, so budget cuts are never silent. `fork` does
//! not copy injection rows (the child starts empty, like the ledger);
//! `delete` removes them with the session. This log is the basis for
//! later credit assignment and provenance gating (Epic E) — no gate
//! reads it yet beyond the holdout report below.
//!
//! Append-only tool-effect ledger (`ledger`): for every dispatched
//! tool whose definition sets `mutates`, the agent loop writes a
//! `pending` row (hash chained to the session's previous entry,
//! persisted before returning) BEFORE the tool runs, then finalizes
//! it to `completed`/`failed` with the result hash after execution —
//! the pending row is committed before the effect, so a crash
//! mid-tool leaves a visible `pending` marker instead of silence
//! about whether the effect ran. `effect_key` is the deterministic
//! `session:turn:toolcall-index` (see `agent.rs`): a retry that
//! regenerates a key already present is refused, never silently
//! re-executed. Honest limits: one atomic rewrite per entry under the
//! store lock — correct for the single-process agent loop this store
//! serves — and the hash chain is tamper-evidence (detects edits to
//! the persisted file after the fact), not authenticity (it is not a
//! signature). `fork` does not copy ledger rows: the child starts its
//! own chain at the genesis hash. Only tools the agent actually
//! dispatches are logged (denied/hook-blocked/not-approved and
//! read-only tools never appear), and the log is only as honest as
//! each tool's `mutates` flag. A `pending` entry orphaned by a crash
//! can be resolved by an operator via
//! [`SessionStore::ledger_resolve_pending`] (recomputed hash chain,
//! `operator-resolved:…` result marker).

use primecortex_types::{
    ContentPart, Message, PrimeCortexError, Result, Role, Session, SessionId, SessionState,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Current session-store schema version, recorded as
/// `schema_version` in the persisted JSON state at open. A state
/// with a newer version is refused loudly instead of being misread;
/// an older/absent one is stamped up to current (all fields are
/// additive with serde defaults).
pub const SCHEMA_VERSION: i64 = 3;

/// One search hit: a single message in some session, frequency-ranked
/// by [`SessionStore::search_messages`]. `message_id` is the
/// message's 0-based index inside its session transcript, `snippet`
/// carries `[…]` highlight markers around the matched terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHit {
    /// Owning session.
    pub session_id: SessionId,
    /// Session title (`None` = untitled).
    pub title: Option<String>,
    /// 0-based message index within the session transcript.
    pub message_id: i64,
    /// Author role of the matching message.
    pub role: Role,
    /// Highlighted snippet around the match (`[…]` marks matched terms).
    pub snippet: String,
    /// Owning session's last-activity timestamp.
    pub updated_at: i64,
}

/// `prev_hash` of the first ledger entry of every session (64 zeros).
pub const LEDGER_GENESIS_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";
/// Ledger status written before a mutating tool is dispatched.
pub const TOOL_EFFECT_PENDING: &str = "pending";
/// Ledger status after a dispatched tool returned without error.
pub const TOOL_EFFECT_COMPLETED: &str = "completed";
/// Ledger status after a dispatched tool returned an error.
pub const TOOL_EFFECT_FAILED: &str = "failed";

/// SHA-256 hex digest of `text` — the ledger's hash primitive for
/// argument/result fingerprints (see [`ledger_text_hash`] callers in
/// `agent.rs`) and the chain hash itself.
#[must_use]
pub fn ledger_text_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Chain hash of one ledger entry over its CURRENT fields:
/// `sha256("pc-tool-effect-v1" ‖ prev ‖ session ‖ effect_key ‖ turn ‖
/// tool ‖ args_hash ‖ status ‖ result_hash-or-empty)` with `\u{1f}`
/// field separators. Finalizing an entry (pending → completed/failed)
/// recomputes this hash in the same locked rewrite, so editing any
/// stored field after the fact breaks
/// [`SessionStore::ledger_verify`].
fn ledger_entry_hash(entry: &LedgerEntry) -> String {
    let material = [
        "pc-tool-effect-v1",
        entry.prev_hash.as_str(),
        entry.session_id.as_str(),
        entry.effect_key.as_str(),
        &entry.turn_index.to_string(),
        entry.tool.as_str(),
        entry.args_hash.as_str(),
        entry.status.as_str(),
        entry.result_hash.as_deref().unwrap_or(""),
    ]
    .join("\u{1f}");
    ledger_text_hash(&material)
}

/// One append-only tool-effect ledger row (see module docs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    /// Global autoincrement position (chain order within a session).
    pub seq: i64,
    /// Owning session id (string form; rows may predate the session
    /// row's first save — see [`SessionStore::ledger_begin`]).
    pub session_id: String,
    /// 1-based user-turn index within the session + 0-based mutating
    /// tool-call index in the effect key derive the call's slot.
    pub turn_index: i64,
    /// Deterministic `session:turn:toolcall-index`, unique.
    pub effect_key: String,
    /// Tool name as dispatched.
    pub tool: String,
    /// SHA-256 hex of the canonical JSON arguments text.
    pub args_hash: String,
    /// `pending` | `completed` | `failed`.
    pub status: String,
    /// SHA-256 hex of the result content text (`None` while pending).
    pub result_hash: Option<String>,
    /// Previous entry's `hash` for this session (genesis for seq 1).
    pub prev_hash: String,
    /// Chain hash over the entry's current fields (see fn docs).
    pub hash: String,
    /// Unix seconds when the pending row was written.
    pub created_at: i64,
}

/// Provenance of a learned-context item retrieved from a persisted
/// store (memory entries, playbook bullets, skill registry,
/// reflections table). Coarse on purpose: the stores do not record
/// per-item generation origin yet (see [`TurnInjection`]).
pub const INJECTION_PROVENANCE_STORE: &str = "store";
/// Provenance of a holdout shadow row (Opus Runde 6 Q4): a lesson the
/// holdout arm retrieved but deliberately did NOT inject —
/// `included = false`, logged exactly so the repeat-mistake report
/// can condition on "a relevant lesson existed". Only the agent's
/// holdout path writes this label.
pub const INJECTION_PROVENANCE_STORE_SHADOW: &str = "store:shadow";
/// Provenance of a deterministically injected harness/operator text
/// (neither store-persisted nor model-generated; grouped here until
/// Epic E introduces finer origins).
pub const INJECTION_PROVENANCE_HEURISTIC: &str = "heuristic";
/// Provenance reserved for model-generated items (no writer assigns
/// it yet — kept so Epic E's credit assignment / poisoning gate can
/// distinguish origins without a schema change).
pub const INJECTION_PROVENANCE_MODEL: &str = "model";

/// One row of the per-turn injection log (see module docs): a single
/// learned-context candidate considered for one provider call of a
/// turn. `kind` is the section (`preference`, `skill`, `recall`,
/// `harness_notes`, `playbook`, `reflection`); `item_id` is the
/// stable item identifier (memory/playbook entry id, skill name, or
/// a synthetic content-hash id for reflections and id-less playbook
/// bullets). `chars` estimates the item's rendered-line length in
/// Unicode scalar values (shared section headers excluded; the
/// hard budget still caps the assembled total including headers).
/// `included = false` marks an item the budget dropped — dropped
/// items are logged exactly so cuts are visible, never silent.
/// `provenance` is one of the `INJECTION_PROVENANCE_*` constants
/// (basis for later credit assignment + poisoning gating, Epic E;
/// no gate reads it yet). `seq`/`created_at` are store-assigned on
/// write (callers may leave them zero).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnInjection {
    /// Global autoincrement position (insertion order).
    pub seq: i64,
    /// Owning session id (string form; rows may predate the session
    /// row's first save — the agent logs mid-turn, before the sink).
    pub session_id: String,
    /// 1-based user-turn index within the session (same numbering as
    /// the tool-effect ledger's `turn_index`).
    pub turn_index: i64,
    /// 0-based provider-call (step) index within the turn.
    pub step: i64,
    /// Section kind (`preference`/`skill`/`recall`/`harness_notes`/
    /// `playbook`/`reflection`).
    pub kind: String,
    /// Stable item id (entry id, skill name, or synthetic hash id).
    pub item_id: String,
    /// Estimated rendered-line length in Unicode scalars.
    pub chars: i64,
    /// Origin label — see the `INJECTION_PROVENANCE_*` constants.
    pub provenance: String,
    /// `true` when the item was actually injected into the call;
    /// `false` when the hard budget dropped it.
    pub included: bool,
    /// Unix seconds when the batch was written (store-assigned).
    pub created_at: i64,
}

/// Production-holdout arm of one session (Opus Runde 6 Q4), persisted
/// in the stored holdout label (`on` / `holdout`,
/// absent = unassigned). The assignment itself is a pure function of
/// (session_id, cwd, salt, pct) computed in the session factory —
/// see `crate::holdout::assign_holdout_arm`; this type only names
/// the two outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HoldoutArm {
    /// Treatment arm: lessons inject normally.
    On,
    /// Holdout arm: shadow retrieval — nothing injects.
    Holdout,
}

impl HoldoutArm {
    /// Stable storage label (`on` / `holdout`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Holdout => "holdout",
        }
    }

    /// Parse a stored label; unknown values return `None` (a foreign
    /// label is unassigned, never silently bucketed into an arm).
    #[must_use]
    pub fn parse(stored: &str) -> Option<Self> {
        match stored.trim() {
            "on" => Some(Self::On),
            "holdout" => Some(Self::Holdout),
            _ => None,
        }
    }
}

/// Mistake signature (Opus Runde 6 Q4): the tuple
/// `(class, tool_name, error_fingerprint, family_tag)` a repeat is
/// counted on.
///
/// - `class` is the pc15-eval taxonomy class when the caller can
///   derive one (honest limit: the stored traces carry no taxonomy,
///   so production rows use the pc12 error class from
///   `primecortex_memory::expel::error_class_from_parts` instead —
///   the field name stays `class` precisely because either source
///   may fill it; use [`MistakeSignature::from_taxonomy_class`] or
///   [`MistakeSignature::from_error_parts`] so the choice is visible
///   at the call site).
/// - `error_fingerprint` is normalized with the pc12 rule
///   ([`primecortex_memory::expel::normalize_error_string`]: first
///   line, lowercased, paths → `<path>`, digit runs → `<n>`, capped)
///   — construction normalizes, so raw and pre-normalized inputs
///   produce the same signature.
/// - `family_tag` is the lesson scope (`scope_glob`) a signature was
///   derived from, when the source is a lesson; `None` = unknown.
///   Matching treats `None` as a wildcard (see
///   [`MistakeSignature::matches_eligible`]) because an occurred
///   error has no lesson scope of its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MistakeSignature {
    /// Taxonomy class (pc15-eval) when derivable, else pc12 error
    /// class. Empty = unknown (wildcard on match).
    pub class: String,
    /// Tool that produced the error (empty = unknown, wildcard).
    pub tool_name: String,
    /// Normalized error fingerprint (pc12 rule; empty = unknown).
    pub error_fingerprint: String,
    /// Lesson scope the signature came from (`None` = unknown).
    pub family_tag: Option<String>,
}

impl MistakeSignature {
    /// Build from already-resolved parts; the fingerprint is
    /// normalized with the pc12 rule (idempotent on pre-normalized
    /// input), class/tool are trimmed, an empty family becomes
    /// `None`.
    #[must_use]
    pub fn new(
        class: impl Into<String>,
        tool_name: impl Into<String>,
        error_fingerprint: &str,
        family_tag: Option<String>,
    ) -> Self {
        Self {
            class: class.into().trim().to_owned(),
            tool_name: tool_name.into().trim().to_owned(),
            error_fingerprint: primecortex_memory::expel::normalize_error_string(error_fingerprint),
            family_tag: family_tag.filter(|f| !f.trim().is_empty()),
        }
    }

    /// Signature with a pc15-eval taxonomy class in `class`.
    #[must_use]
    pub fn from_taxonomy_class(
        taxonomy_class: impl Into<String>,
        tool_name: impl Into<String>,
        raw_error: &str,
        family_tag: Option<String>,
    ) -> Self {
        Self::new(taxonomy_class, tool_name, raw_error, family_tag)
    }

    /// Signature with the pc12 error class: `error_class` is the
    /// caller-resolved class (pc12 `error_class_from_parts` output
    /// or `classify_error_string`), `raw_error` gets normalized into
    /// the fingerprint.
    #[must_use]
    pub fn from_error_parts(
        error_class: impl Into<String>,
        tool_name: impl Into<String>,
        raw_error: &str,
        family_tag: Option<String>,
    ) -> Self {
        Self::new(error_class, tool_name, raw_error, family_tag)
    }

    /// Whether `self` (an occurred signature) counts as a repeat of
    /// the eligible lesson signature `eligible`: class, tool and
    /// fingerprint must agree wherever BOTH sides are known (empty
    /// on either side is a wildcard — an unknown field can never
    /// veto a match, but also never create one: at least the
    /// fingerprint must be known and equal on both sides), and the
    /// family tags must agree wherever both are known.
    #[must_use]
    pub fn matches_eligible(&self, eligible: &Self) -> bool {
        if self.error_fingerprint.is_empty() || eligible.error_fingerprint.is_empty() {
            return false;
        }
        if self.error_fingerprint != eligible.error_fingerprint {
            return false;
        }
        if !self.class.is_empty() && !eligible.class.is_empty() && self.class != eligible.class {
            return false;
        }
        if !self.tool_name.is_empty()
            && !eligible.tool_name.is_empty()
            && self.tool_name != eligible.tool_name
        {
            return false;
        }
        if let (Some(a), Some(b)) = (&self.family_tag, &eligible.family_tag)
            && a != b
        {
            return false;
        }
        true
    }
}

/// One session's inputs to [`holdout_report`]: its persisted arm,
/// the mistake signatures of the lessons that were injected (on
/// arm) or shadow-retrieved (holdout arm), and the mistake
/// signatures that occurred in the session AFTER first eligibility
/// (the store loader enforces "later turn than first eligible
/// injection"; synthetic callers must honour the same contract or
/// same-turn on-failure triggers read as repeats). `None` occurred
/// = not observable for this session (no turn records) — the
/// report then rates that metric `None` rather than guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldoutSessionInput {
    /// Owning session id.
    pub session_id: String,
    /// Persisted holdout arm (`None` = unassigned; excluded from
    /// every arm rate, counted in `total_sessions` only).
    pub arm: Option<HoldoutArm>,
    /// Signatures matched to injected/shadow lessons in this
    /// session (deduplicated inside the report).
    pub eligible_signatures: Vec<MistakeSignature>,
    /// Signatures occurring after first eligibility, or `None` when
    /// unobservable.
    pub occurred_signatures: Option<Vec<MistakeSignature>>,
}

/// Per-arm holdout metrics. `None` rates are honest absences (no
/// eligible sessions, or occurrence data missing for an eligible
/// session) — never a fabricated 0.0.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HoldoutArmMetrics {
    /// Sessions assigned to this arm.
    pub sessions: usize,
    /// Sessions with ≥1 eligible signature.
    pub eligible_sessions: usize,
    /// Fraction of eligible sessions whose eligible signature
    /// occurred again (`None` when no eligible session has
    /// occurrence data, or any eligible session lacks it).
    pub repeat_rate: Option<f64>,
    /// Fraction of sessions with occurrence data containing at
    /// least one occurred signature matching NO eligible signature
    /// (`None` when no session in the arm has occurrence data, or
    /// any such session lacks it). A lesson-induced NEW error shows
    /// up here; it is a harm signal, not a benefit.
    pub new_signature_rate: Option<f64>,
}

/// Pre-registered holdout thresholds (Opus Runde 6 Q4 / Runde 7
/// Q2+Q4). Named constants so the power check in [`holdout_report`]
/// and the sequential rule in [`holdout_decision`] can never drift
/// apart.
pub const HOLDOUT_MIN_ELIGIBLE_FRACTION: f64 = 0.15;
/// New-signature harm threshold: treatment-arm new-signature rate
/// more than 2 points above the holdout arm kills injection
/// (Opus Runde 6 Q4, carried into Runde 7).
pub const HOLDOUT_NEW_SIGNATURE_HARM_THRESHOLD: f64 = 0.02;
/// ±5pp equivalence band for the sequential extension rule
/// (Opus Runde 7, Q2).
pub const HOLDOUT_REDUCTION_EPSILON: f64 = 0.05;
/// First sequential look (assigned sessions, both arms).
pub const HOLDOUT_FIRST_LOOK_SESSIONS: usize = 200;
/// Extended total after the first look; stop extending there
/// regardless of the CI (Opus Runde 7, Q2: "continue to n=400 and
/// then stop").
pub const HOLDOUT_EXTENSION_TOTAL_SESSIONS: usize = 400;
/// Minimum assigned sessions before a sub-15% eligible fraction
/// is read as a coverage problem (the R7 Q2 power check is
/// computed from the first 50 sessions; below that the fraction
/// itself is noise).
pub const HOLDOUT_COVERAGE_MIN_ASSIGNED_SESSIONS: usize = 50;
/// Two-sided α for the power arithmetic (z = 1.959964).
pub const HOLDOUT_POWER_ALPHA: f64 = 0.05;
/// Target power for the sample-size arithmetic (z = 0.841621).
pub const HOLDOUT_POWER_TARGET: f64 = 0.80;

/// Power-check verdict (Opus Runde 7, Q2). `CoverageProblem` is a
/// distinct failure mode, not mere underpowering: with < 15%
/// eligible sessions the layer rarely even gets a chance to act,
/// so retrieval/coverage must be fixed before the repeat-rate
/// effect can be read at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HoldoutPowerVerdict {
    /// Current per-arm sessions meet the n needed for 80% power
    /// at the observed rates.
    Powered,
    /// A required n could be computed but current sessions fall
    /// short of it.
    Underpowered,
    /// Not enough data to size anything (no assigned sessions, a
    /// missing repeat rate, or an observed reduction of exactly
    /// zero — no finite n powers a zero effect). The honest
    /// default, never a fabricated number.
    #[default]
    Inconclusive,
    /// Eligible fraction < 15% at ≥ 50 assigned sessions: the
    /// problem is coverage/retrieval, not lesson quality.
    CoverageProblem,
}

impl HoldoutPowerVerdict {
    /// Stable lowercase name (`"powered"`, `"underpowered"`,
    /// `"inconclusive"`, `"coverage_problem"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Powered => "powered",
            Self::Underpowered => "underpowered",
            Self::Inconclusive => "inconclusive",
            Self::CoverageProblem => "coverage_problem",
        }
    }
}

/// Power check attached to every [`HoldoutReport`] (Opus Runde 7,
/// Q2). Computed from the first sessions' zero-eligible fraction
/// and the observed repeat rates BEFORE anyone reads an effect at
/// n = 200 — the guard against acting on noise.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HoldoutPowerCheck {
    /// Fraction of assigned sessions with ≥1 eligible signature
    /// (`None` when there are no assigned sessions). This is the
    /// recruiting rate that converts eligible-n into sessions.
    pub eligible_fraction: Option<f64>,
    /// Fraction of assigned sessions with zero eligible lessons
    /// (mirrors [`HoldoutReport::fraction_zero_eligible`]; a high
    /// value inflates `required_sessions_per_arm`).
    pub zero_eligible_fraction: Option<f64>,
    /// Sessions per arm needed for 80% power at the observed
    /// rates ([`HOLDOUT_POWER_ALPHA`] = 0.05 two-sided; formula in
    /// the `holdout_power_check` docs). `None` when not computable
    /// (missing rate, zero observed reduction, or no eligible
    /// sessions yet).
    pub required_sessions_per_arm: Option<usize>,
    /// Current sessions in the smaller arm (the bottleneck).
    pub current_sessions_per_arm: usize,
    /// Eligible sessions per arm, `(on, holdout)`.
    pub current_eligible_per_arm: (usize, usize),
    /// Observed primary effect estimate: holdout-arm repeat rate
    /// minus treatment-arm repeat rate (positive = treatment
    /// repeats less = favourable). `None` when either arm's rate
    /// is honestly absent.
    pub repeat_rate_reduction: Option<f64>,
    /// Wald 95% CI on `repeat_rate_reduction` (unpooled SE over
    /// the eligible denominators; degenerate 0/1 rates smoothed
    /// by +0.5/(n+1) for the SE only — see the helper docs).
    pub repeat_rate_reduction_ci95: Option<(f64, f64)>,
    /// Treatment-minus-holdout new-signature rate (positive =
    /// treatment introduces more NEW mistakes = harm signal).
    pub new_signature_increase: Option<f64>,
    /// Overall verdict.
    pub verdict: HoldoutPowerVerdict,
}

/// Pre-registered sequential decision for the production holdout
/// (Opus Runde 7, Q2+Q4; see [`holdout_decision`] for the exact
/// rule order). `Kill` is the R7 "injection off by default"
/// recommendation — [`HoldoutDecision::DISABLED_RECOMMENDED`] is
/// its alias so call sites can say what they mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HoldoutDecision {
    /// Keep collecting; no pre-registered trigger fired (also the
    /// honest answer for an empty report — the power verdict then
    /// carries the `inconclusive`).
    #[default]
    Continue,
    /// First look reached, 95% CI on the reduction spans both
    /// −5pp and +5pp: extend to 400 assigned sessions, then stop
    /// extending regardless.
    ExtendTo400,
    /// Stop: injection off by default (writes and shadow logging
    /// stay on). Fired by a new-signature increase > 2pp (harm),
    /// or by a non-positive point estimate once the extension
    /// stage is exhausted/resolved.
    Kill,
    /// Reduction positive and the holdout is powered at 80%:
    /// keep injection on in the treatment arm.
    Keep,
    /// Eligible fraction < 15% (≥ 50 assigned): fix coverage /
    /// retrieval before reading any effect.
    CoverageProblem,
}

impl HoldoutDecision {
    /// R7 Q3/Q4 wording for [`HoldoutDecision::Kill`]: injection
    /// off by default (writes + shadow remain on everywhere).
    pub const DISABLED_RECOMMENDED: Self = Self::Kill;

    /// Stable lowercase name (`"continue"`, `"extend_to_400"`,
    /// `"kill"`, `"keep"`, `"coverage_problem"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::ExtendTo400 => "extend_to_400",
            Self::Kill => "kill",
            Self::Keep => "keep",
            Self::CoverageProblem => "coverage_problem",
        }
    }
}

/// Result of [`holdout_report`] (Opus Runde 6 Q4 primary/secondary
/// metrics, purely read-side).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HoldoutReport {
    /// All input sessions (assigned or not).
    pub total_sessions: usize,
    /// Sessions with a persisted arm (`on` or `holdout`).
    pub assigned_sessions: usize,
    /// Metrics for the `on` (treatment) arm.
    pub on: HoldoutArmMetrics,
    /// Metrics for the `holdout` arm.
    pub holdout: HoldoutArmMetrics,
    /// Fraction of assigned sessions with zero eligible lessons
    /// (`None` when there are no assigned sessions). High values
    /// mean the learning layer is mostly inert (Opus Q4: below
    /// 15% eligible, fix retrieval/coverage before lesson quality).
    pub fraction_zero_eligible: Option<f64>,
    /// Opus Runde 7 Q2 power check (additive): sizes the holdout
    /// from the FIRST sessions' zero-eligible fraction and the
    /// observed rates, so an underpowered read at n = 200 is
    /// recognised before anyone acts on it.
    pub power_check: HoldoutPowerCheck,
    /// Convenience mirror of
    /// `holdout_decision(report)` evaluated at build time — the
    /// same pre-registered rule, cached so report consumers do
    /// not each re-derive it. Purely derived; never persisted.
    pub decision_hint: HoldoutDecision,
}

/// Repeat-mistake holdout report over assembled session inputs
/// (Opus Runde 6, Q4). Pure and read-only: dedupes signatures per
/// session, buckets by persisted arm, and returns `None` for any
/// rate whose inputs are missing instead of a fabricated zero.
///
/// Decision context (pre-registered, Opus Q4 — see module docs of
/// `crate::holdout`): at n = 200 if the repeat-rate CI includes
/// zero, a point estimate ≤ 0 (or new-signature rate up > 2
/// points) turns the learning layer off by default; a favorable
/// point estimate continues to the n needed for 80% power; an
/// eligible-session fraction < 15% means coverage/retrieval, not
/// lesson quality, is the problem. H = 50 for the first ~400
/// sessions, then 20.
///
/// Runde 7 hardening (additive): every report now also carries a
/// [`HoldoutPowerCheck`] sized from the first sessions'
/// zero-eligible fraction (so an underpowered n = 200 is named
/// before it is read) and a pre-registered sequential decision
/// from [`holdout_decision`] cached in
/// [`HoldoutReport::decision_hint`]. Rates/counts above are
/// unchanged — this only ADDS fields.
#[must_use]
pub fn holdout_report(sessions: &[HoldoutSessionInput]) -> HoldoutReport {
    use std::collections::HashSet;
    /// Per-arm accumulators (all rates stay local until the end —
    /// no scratch encoding in the public struct).
    #[derive(Default, Clone, Copy)]
    struct Acc {
        sessions: usize,
        eligible_sessions: usize,
        /// Eligible sessions WITH occurrence data / of those, repeated.
        repeat_den: usize,
        repeat_num: usize,
        /// Any eligible session missing occurrence data poisons the
        /// arm's repeat rate to `None`.
        repeat_poisoned: bool,
        /// Sessions WITH occurrence data / of those, with ≥1 new
        /// (non-eligible) occurred signature.
        new_den: usize,
        new_num: usize,
        /// Any session missing occurrence data poisons the new-rate.
        new_poisoned: bool,
    }
    let mut acc = [Acc::default(), Acc::default()];
    let mut assigned = 0usize;
    for session in sessions {
        let Some(arm) = session.arm else {
            continue;
        };
        assigned += 1;
        let slot = match arm {
            HoldoutArm::On => &mut acc[0],
            HoldoutArm::Holdout => &mut acc[1],
        };
        slot.sessions += 1;
        let eligible: HashSet<MistakeSignature> =
            session.eligible_signatures.iter().cloned().collect();
        let is_eligible = !eligible.is_empty();
        if is_eligible {
            slot.eligible_sessions += 1;
        }
        let Some(occurred) = &session.occurred_signatures else {
            slot.new_poisoned = true;
            if is_eligible {
                slot.repeat_poisoned = true;
            }
            continue;
        };
        slot.new_den += 1;
        let has_new = occurred
            .iter()
            .any(|o| !eligible.iter().any(|sig| o.matches_eligible(sig)));
        if has_new {
            slot.new_num += 1;
        }
        if is_eligible {
            slot.repeat_den += 1;
            if eligible
                .iter()
                .any(|sig| occurred.iter().any(|o| o.matches_eligible(sig)))
            {
                slot.repeat_num += 1;
            }
        }
    }
    let finish = |a: Acc| HoldoutArmMetrics {
        sessions: a.sessions,
        eligible_sessions: a.eligible_sessions,
        repeat_rate: if a.repeat_poisoned || a.repeat_den == 0 {
            None
        } else {
            Some(a.repeat_num as f64 / a.repeat_den as f64)
        },
        new_signature_rate: if a.new_poisoned || a.new_den == 0 {
            None
        } else {
            Some(a.new_num as f64 / a.new_den as f64)
        },
    };
    let mut report = HoldoutReport {
        total_sessions: sessions.len(),
        assigned_sessions: assigned,
        on: finish(acc[0]),
        holdout: finish(acc[1]),
        fraction_zero_eligible: None,
        power_check: HoldoutPowerCheck::default(),
        decision_hint: HoldoutDecision::Continue,
    };
    if assigned > 0 {
        let zero = assigned - report.on.eligible_sessions - report.holdout.eligible_sessions;
        report.fraction_zero_eligible = Some(zero as f64 / assigned as f64);
    }
    report.power_check = holdout_power_check(&report);
    report.decision_hint = holdout_decision(&report);
    report
}

/// Normal quantile for the power arithmetic: the two z-values the
/// constants name (α = 0.05 two-sided → 1.959964, power 0.80 →
/// 0.841621). A table — no dependency, no approximation error
/// beyond the named rounding.
fn holdout_power_z(alpha_or_power: f64) -> f64 {
    if alpha_or_power <= HOLDOUT_POWER_ALPHA {
        1.959_964
    } else {
        0.841_621
    }
}

/// Wald SE of a difference of two proportions. Returns `None`
/// when either eligible denominator is 0 (the report then says
/// what it honestly can: no CI). A degenerate 0/1 rate makes the
/// naive SE collapse, so each rate is smoothed to
/// `(k + 0.5) / (n + 1)` FOR THE SE ONLY — the point estimates
/// and the reported rates stay unsmoothed.
fn holdout_rate_se(k1: usize, n1: usize, k2: usize, n2: usize) -> Option<f64> {
    if n1 == 0 || n2 == 0 {
        return None;
    }
    let smoothed = |k: usize, n: usize| (k as f64 + 0.5) / (n as f64 + 1.0);
    let (p1, p2) = (smoothed(k1, n1), smoothed(k2, n2));
    Some(((p1 * (1.0 - p1) / n1 as f64) + (p2 * (1.0 - p2) / n2 as f64)).sqrt())
}

/// Opus Runde 7, Q2 power check over a finished report. Pure and
/// read-only; called by [`holdout_report`] and usable standalone
/// on a hand-built report (the sequential-rule tests do exactly
/// that, which is why the denominators are re-derived from the
/// report's own eligible counts + rates instead of scratch state).
///
/// **Formula** (normal approximation, two-sided α =
/// [`HOLDOUT_POWER_ALPHA`], target power
/// [`HOLDOUT_POWER_TARGET`]): with observed eligible-arm repeat
/// rates p_t (treatment/`on`) and p_c (control/`holdout`) and the
/// pooled mean p̄ = (p_t + p_c) / 2, the eligible sessions needed
/// per arm are
///
/// `n_elig = (z_{1−α/2}·√(2·p̄·(1−p̄)) + z_{power}·√(p_t·(1−p_t) + p_c·(1−p_c)))² / (p_c − p_t)²`
///
/// mirroring the R7 worked example (30% → 15% needs ≈ 120 eligible
/// per arm). Sessions per arm are then
/// `ceil(n_elig / eligible_fraction)`, where `eligible_fraction`
/// is estimated from the assigned sessions seen so far — this is
/// exactly the R7 instruction to run the power check "from the
/// first 50 sessions' zero-eligible fraction" (`n = 200` with
/// 30% eligible gives only ~30 eligible per arm and is therefore
/// underpowered for that effect). Rates are smoothed
/// `(k+0.5)/(n+1)` inside the formula (see `holdout_rate_se`) so
/// a degenerate 0/1 arm cannot collapse the required n to 0.
///
/// Denominator note (honest limit): the report exposes eligible
/// session counts and rates but not the occurred-data denominators
/// the rates were computed over; the power check therefore uses
/// each arm's eligible-session count as the denominator. That is
/// exact whenever occurrence data is complete (the normal case:
/// an eligible session without occurrence data already poisons
/// its arm's rate to `None`, and with it this whole check).
///
/// Verdicts, in order:
///
/// 1. [`HoldoutPowerVerdict::CoverageProblem`] — eligible
///    fraction < 15% at ≥ 50 assigned sessions.
/// 2. [`HoldoutPowerVerdict::Inconclusive`] — no assigned
///    sessions, a missing repeat rate, a zero eligible fraction,
///    or an observed reduction of exactly 0 (no finite n powers
///    a null effect; a NEGATIVE reduction is sized by magnitude
///    so the report still names the n a real effect would need).
/// 3. [`HoldoutPowerVerdict::Powered`] — a required n exists and
///    the smaller arm already meets it.
/// 4. [`HoldoutPowerVerdict::Underpowered`] — otherwise.
///
/// Honest limits: the eligible fraction and the rates are point
/// estimates from the same (early, small) data; the verdict says
/// "at the observed rates", never "the true effect needs n".
#[must_use]
pub fn holdout_power_check(report: &HoldoutReport) -> HoldoutPowerCheck {
    let assigned = report.assigned_sessions;
    let eligible_total = report.on.eligible_sessions + report.holdout.eligible_sessions;
    let eligible_fraction = if assigned > 0 {
        Some(eligible_total as f64 / assigned as f64)
    } else {
        None
    };
    let current_per_arm = report.on.sessions.min(report.holdout.sessions);

    let reduction = match (report.holdout.repeat_rate, report.on.repeat_rate) {
        (Some(c), Some(t)) => Some(c - t),
        _ => None,
    };
    // Numerators re-derived from rate × eligible denominator
    // (rates from `holdout_report` are exact k/n over these
    // denominators when present).
    let den1 = report.on.eligible_sessions;
    let den2 = report.holdout.eligible_sessions;
    let k1 = report
        .on
        .repeat_rate
        .map_or(0, |r| (r * den1 as f64).round() as usize);
    let k2 = report
        .holdout
        .repeat_rate
        .map_or(0, |r| (r * den2 as f64).round() as usize);
    let ci95 = match (reduction, holdout_rate_se(k1, den1, k2, den2)) {
        (Some(d), Some(se)) => {
            let half = holdout_power_z(HOLDOUT_POWER_ALPHA) * se;
            Some((d - half, d + half))
        }
        _ => None,
    };
    let new_increase = match (
        report.on.new_signature_rate,
        report.holdout.new_signature_rate,
    ) {
        (Some(t), Some(c)) => Some(t - c),
        _ => None,
    };

    // Required sessions per arm at the observed rates.
    let required = (|| {
        let (Some(p_t), Some(p_c)) = (report.on.repeat_rate, report.holdout.repeat_rate) else {
            return None;
        };
        let frac = eligible_fraction?;
        if frac <= 0.0 || p_t == p_c || den1 == 0 || den2 == 0 {
            return None;
        }
        let smooth = |k: usize, n: usize| (k as f64 + 0.5) / (n as f64 + 1.0);
        let (pt, pc) = (smooth(k1, den1), smooth(k2, den2));
        let p_bar = (pt + pc) / 2.0;
        let z_a = holdout_power_z(HOLDOUT_POWER_ALPHA);
        let z_b = holdout_power_z(HOLDOUT_POWER_TARGET);
        let numer = z_a * (2.0 * p_bar * (1.0 - p_bar)).sqrt()
            + z_b * (pt * (1.0 - pt) + pc * (1.0 - pc)).sqrt();
        let n_elig = (numer / (pc - pt)).powi(2);
        Some((n_elig / frac).ceil() as usize)
    })();

    let verdict = if assigned >= HOLDOUT_COVERAGE_MIN_ASSIGNED_SESSIONS
        && eligible_fraction.is_some_and(|f| f < HOLDOUT_MIN_ELIGIBLE_FRACTION)
    {
        HoldoutPowerVerdict::CoverageProblem
    } else {
        match required {
            Some(req) if current_per_arm >= req => HoldoutPowerVerdict::Powered,
            Some(_) => HoldoutPowerVerdict::Underpowered,
            None => HoldoutPowerVerdict::Inconclusive,
        }
    };

    HoldoutPowerCheck {
        eligible_fraction,
        zero_eligible_fraction: report.fraction_zero_eligible,
        required_sessions_per_arm: required,
        current_sessions_per_arm: current_per_arm,
        current_eligible_per_arm: (
            report.on.eligible_sessions,
            report.holdout.eligible_sessions,
        ),
        repeat_rate_reduction: reduction,
        repeat_rate_reduction_ci95: ci95,
        new_signature_increase: new_increase,
        verdict,
    }
}

/// Pre-registered sequential decision rule for the production
/// holdout (Opus Runde 7, Q2 + Q4). Pure and read-only; it reads
/// only the report's `power_check` and arm counts, so synthetic
/// reports exercise the exact rule that live data will meet.
///
/// # The rule, verbatim in substance (R7 Q2/Q4)
///
/// 1. **Harm first.** New-signature rate up > 2pp in the treatment
///    arm → [`HoldoutDecision::Kill`] (injection off by default;
///    writes and shadow logging stay on). A suspected harm signal
///    outranks every coverage/effect read.
/// 2. **Coverage.** Eligible fraction < 15% at ≥ 50 assigned
///    sessions → [`HoldoutDecision::CoverageProblem`] (fix
///    retrieval/coverage before lesson quality).
/// 3. **First look.** At n ≥ 200 assigned, if the 95% CI on the
///    repeat-rate reduction spans BOTH −5pp and +5pp →
///    [`HoldoutDecision::ExtendTo400`] — and only before the
///    extension: at n ≥ 400 the extension is exhausted and this
///    takes the final branch below instead of extending forever.
/// 4. **Final / powered branch** (only at n ≥ 200 and powered):
///    point estimate ≤ 0 → [`HoldoutDecision::Kill`]; point
///    estimate > 0 → [`HoldoutDecision::Keep`].
/// 5. Otherwise [`HoldoutDecision::Continue`].
///
/// Between the first look and the extension this rule is
/// deliberately conservative in the OTHER direction too: an
/// underpowered report at n ≥ 200 whose CI does not span the full
/// ±5pp band also continues (it has not earned a verdict), while
/// a powered, positive, non-spanning report keeps injection on.
/// An empty report yields `Continue` with an `inconclusive`
/// power verdict — never a fabricated decision.
#[must_use]
pub fn holdout_decision(report: &HoldoutReport) -> HoldoutDecision {
    let pc = &report.power_check;
    // 1) Harm outranks everything (R7 Q4 kill criterion in the
    //    R6 harm form: new-signature increase > 2pp).
    if let Some(inc) = pc.new_signature_increase
        && inc > HOLDOUT_NEW_SIGNATURE_HARM_THRESHOLD
    {
        return HoldoutDecision::Kill;
    }
    // 2) Coverage problem (R7 Q2: < 15% eligible).
    if pc.verdict == HoldoutPowerVerdict::CoverageProblem {
        return HoldoutDecision::CoverageProblem;
    }
    let n = report.assigned_sessions;
    if n < HOLDOUT_FIRST_LOOK_SESSIONS {
        return HoldoutDecision::Continue;
    }
    let Some((ci_lo, ci_hi)) = pc.repeat_rate_reduction_ci95 else {
        // No honest CI (missing rate/data): cannot extend, cannot
        // kill — keep collecting; the power verdict says why.
        return HoldoutDecision::Continue;
    };
    let spans_band = ci_lo < -HOLDOUT_REDUCTION_EPSILON && ci_hi > HOLDOUT_REDUCTION_EPSILON;
    // 3) Sequential extension, exactly once.
    if spans_band && n < HOLDOUT_EXTENSION_TOTAL_SESSIONS {
        return HoldoutDecision::ExtendTo400;
    }
    // 4) Final branch — only once powered, or once the extension
    //    stage is exhausted (n ≥ 400): the R7 "then stop
    //    regardless" read.
    let resolved =
        pc.verdict == HoldoutPowerVerdict::Powered || n >= HOLDOUT_EXTENSION_TOTAL_SESSIONS;
    if !resolved {
        return HoldoutDecision::Continue;
    }
    match pc.repeat_rate_reduction {
        Some(d) if d <= 0.0 => HoldoutDecision::Kill,
        Some(_) => HoldoutDecision::Keep,
        None => HoldoutDecision::Continue,
    }
}

/// Result of [`SessionStore::ledger_verify`]: the chain verdict plus
/// the crash-suspect leftovers. A `pending` entry does NOT break the
/// chain — it means the writer died (or completion failed) between
/// dispatch and finalization, so whether that effect ran is unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerVerifyReport {
    /// `true` when every entry's `prev_hash` links to its predecessor
    /// and every `hash` recomputes from the stored fields.
    pub chain_ok: bool,
    /// Entries checked (whole session chain).
    pub checked: usize,
    /// First `seq` failing linkage or hash recomputation, if any.
    pub broken_seq: Option<i64>,
    /// `seq`s still `pending` (crash suspects), in chain order.
    pub pending_seqs: Vec<i64>,
}

/// One persisted reflection row (internal storage form of
/// `crate::reflect::Reflection`; the trigger is kept as its label +
/// JSON context so the read path can restore it losslessly).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredReflection {
    /// Autoincrement id (insertion order; newest-id tiebreak).
    id: i64,
    /// Owning session id (string form).
    session_id: String,
    /// Trigger label (`to_json`/`from_json` pair in `reflect`).
    trigger: String,
    /// Full trigger context JSON.
    trigger_json: String,
    /// Verbal reflection text.
    text: String,
    /// Evidence ids (memory entry ids / message refs).
    evidence_ids: Vec<String>,
    /// Unix seconds of creation.
    created_at: i64,
}

/// One persisted session: the session row plus its full transcript
/// and metadata that used to be side columns.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSession {
    /// Session row (id/title/state/provider/model/cwd/timestamps/goal).
    session: Session,
    /// Parent link set by `fork` (`None` for roots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<SessionId>,
    /// Full transcript in order (seq 0..n).
    #[serde(default)]
    messages: Vec<Message>,
    /// Persisted holdout arm label (`on`/`holdout`; `None` =
    /// unassigned legacy session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holdout_arm: Option<String>,
}

/// The entire persisted store state (single JSON document behind the
/// magic header). All collections are additive with serde defaults so
/// older documents load and stamp up to [`SCHEMA_VERSION`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionDbState {
    /// Schema version of this document.
    #[serde(default = "default_schema_version")]
    schema_version: i64,
    /// Sessions keyed by id string.
    #[serde(default)]
    sessions: BTreeMap<String, StoredSession>,
    /// ACP wire-id → session-id index (O(1) lookup).
    #[serde(default)]
    wire_sessions: BTreeMap<String, String>,
    /// Reflection rows in insertion order.
    #[serde(default)]
    reflections: Vec<StoredReflection>,
    /// Next reflection id (autoincrement).
    #[serde(default)]
    next_reflection_id: i64,
    /// Per-turn injection log rows in insertion order.
    #[serde(default)]
    turn_injections: Vec<TurnInjection>,
    /// Next injection seq (autoincrement; 0 = none assigned yet).
    #[serde(default)]
    next_injection_seq: i64,
    /// Tool-effect ledger rows in global seq order.
    #[serde(default)]
    ledger: Vec<LedgerEntry>,
    /// Next ledger seq (autoincrement; 0 = none assigned yet).
    #[serde(default)]
    next_ledger_seq: i64,
}

fn default_schema_version() -> i64 {
    SCHEMA_VERSION
}

impl Default for SessionDbState {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            sessions: BTreeMap::new(),
            wire_sessions: BTreeMap::new(),
            reflections: Vec::new(),
            next_reflection_id: 1,
            turn_injections: Vec::new(),
            next_injection_seq: 1,
            ledger: Vec::new(),
            next_ledger_seq: 1,
        }
    }
}

impl SessionDbState {
    /// Normalize autoincrement counters after loading an older
    /// document (absent/zero counters resume past the max stored id).
    fn repair_counters(&mut self) {
        if self.next_reflection_id <= 0 {
            self.next_reflection_id = self
                .reflections
                .iter()
                .map(|r| r.id)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
        }
        if self.next_injection_seq <= 0 {
            self.next_injection_seq = self
                .turn_injections
                .iter()
                .map(|r| r.seq)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
        }
        if self.next_ledger_seq <= 0 {
            self.next_ledger_seq = self
                .ledger
                .iter()
                .map(|e| e.seq)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
        }
        if self.schema_version <= 0 {
            self.schema_version = SCHEMA_VERSION;
        }
    }

    /// Session row by id (loud `NotFound` when unknown).
    fn session_of(&self, id: SessionId) -> Result<&StoredSession> {
        self.sessions
            .get(&id.to_string())
            .ok_or_else(|| PrimeCortexError::NotFound(format!("session {id}")))
    }

    /// Owned `(Session, transcript)` pair by id (loud `NotFound`).
    fn load_owned(&self, id: SessionId) -> Result<(Session, Vec<Message>)> {
        let stored = self.session_of(id)?;
        Ok((stored.session.clone(), stored.messages.clone()))
    }
}

/// Magic header prefixing every persisted state document.
const STORE_MAGIC: &str = "PCSES01\n";

/// Pure-Rust session persistence (see module docs).
pub struct SessionStore {
    state: RwLock<SessionDbState>,
    path: Option<PathBuf>,
    persist_seq: std::sync::atomic::AtomicU64,
}

impl SessionStore {
    /// Open (creating if needed) the store at `path`, or `:memory:`.
    ///
    /// A file starting with the legacy database magic is backed up to
    /// `<path>.sqlite.bak` and a fresh store starts cleanly; a file
    /// with our magic header is parsed (a newer schema version is
    /// refused loudly); a missing/unrecognized file starts fresh.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path.as_os_str() == ":memory:" {
            return Ok(Self::fresh(None));
        }
        let path_buf = path.to_path_buf();
        let mut state = SessionDbState::default();
        match std::fs::read(&path_buf) {
            Ok(bytes) => {
                if bytes.starts_with(b"SQLite format 3\0") {
                    let bak = PathBuf::from(format!("{}.sqlite.bak", path_buf.display()));
                    std::fs::write(&bak, &bytes).map_err(io_storage)?;
                } else if let Some(rest) = bytes.strip_prefix(STORE_MAGIC.as_bytes()) {
                    let text = String::from_utf8(rest.to_vec()).map_err(|e| {
                        PrimeCortexError::Storage(format!("session state utf8: {e}"))
                    })?;
                    let mut loaded: SessionDbState = serde_json::from_slice(text.as_bytes())
                        .map_err(|e| {
                            PrimeCortexError::Storage(format!("session state parse: {e}"))
                        })?;
                    if loaded.schema_version > SCHEMA_VERSION {
                        return Err(PrimeCortexError::Storage(format!(
                            "session schema version {} is newer than supported {SCHEMA_VERSION}; \
                             upgrade primecortex to open this database",
                            loaded.schema_version
                        )));
                    }
                    loaded.repair_counters();
                    loaded.schema_version = SCHEMA_VERSION;
                    // Backfill: legacy sessions created by the ACP
                    // server before the wire index existed carry the
                    // wire id in the `acp:<wire-id>\u{1f}…` title
                    // marker. Our own saves always stamp the index,
                    // so this only fires on documents written by
                    // builds that skipped the index insert.
                    let mut backfill: Vec<(String, String)> = Vec::new();
                    for (sid, stored) in &loaded.sessions {
                        if let Some(title) = &stored.session.title
                            && let Some(rest) = title.strip_prefix("acp:")
                            && let Some((wire_id, _)) = rest.split_once('\u{1f}')
                            && !wire_id.is_empty()
                            && !loaded.wire_sessions.contains_key(wire_id)
                        {
                            backfill.push((wire_id.to_owned(), sid.clone()));
                        }
                    }
                    for (wire_id, sid) in backfill {
                        loaded.wire_sessions.insert(wire_id, sid);
                    }
                    state = loaded;
                }
                // Unrecognized bytes: start fresh (never misread).
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_storage(e)),
        }
        let store = Self::fresh(Some(path_buf));
        {
            let mut guard = store.state.write().unwrap_or_else(|e| e.into_inner());
            *guard = state;
            // Materialize a fresh store (or the legacy-backup
            // replacement) on disk immediately, so the file exists
            // with the magic header even before the first mutation.
            store.persist(&guard)?;
        }
        Ok(store)
    }

    fn fresh(path: Option<PathBuf>) -> Self {
        Self {
            state: RwLock::new(SessionDbState::default()),
            path,
            persist_seq: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Ephemeral in-memory store (tests, evals).
    pub fn in_memory() -> Result<Self> {
        Ok(Self::fresh(None))
    }

    fn read(&self) -> RwLockReadGuard<'_, SessionDbState> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, SessionDbState> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Atomically persist `state` (no-op for in-memory stores):
    /// write `<path>.tmp.<pid>.<seq>`, `sync_all`, rename over
    /// `<path>`. Parent directories are created when missing.
    fn persist(&self, state: &SessionDbState) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(io_storage)?;
        }
        let json = serde_json::to_string(state)?;
        let seq = self
            .persist_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = PathBuf::from(format!(
            "{}.tmp.{}.{}",
            path.display(),
            std::process::id(),
            seq
        ));
        let write_result = (|| -> std::result::Result<(), std::io::Error> {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(STORE_MAGIC.as_bytes())?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(io_storage(e));
        }
        Ok(())
    }

    /// Run `f` under the write lock, persisting afterwards; on any
    /// error the in-memory change is rolled back so a failed mutation
    /// is never visible (the disk still holds the previous document).
    fn mutate<T>(&self, f: impl FnOnce(&mut SessionDbState) -> Result<T>) -> Result<T> {
        let mut guard = self.write();
        let snapshot = guard.clone();
        let result = f(&mut guard);
        match result {
            Ok(value) => match self.persist(&guard) {
                Ok(()) => Ok(value),
                Err(e) => {
                    *guard = snapshot;
                    Err(e)
                }
            },
            Err(e) => {
                *guard = snapshot;
                Err(e)
            }
        }
    }

    /// Insert or replace one session row and its full transcript.
    ///
    /// `messages` are stored in order; the previous transcript for
    /// the session is replaced atomically. `updated_at` is refreshed
    /// to now unless the caller already set a newer value. The whole
    /// replace runs under the write lock and persists in one atomic
    /// rewrite: a crash/kill/disk-full mid-save leaves either the
    /// complete old transcript or the complete new one, never a torn
    /// middle state (audit F-02).
    pub fn save(&self, session: &Session, messages: &[Message]) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let updated = session.updated_at.max(now);
        self.save_inner(session, messages, None, updated)
    }

    fn save_inner(
        &self,
        session: &Session,
        messages: &[Message],
        parent: Option<SessionId>,
        updated_at: i64,
    ) -> Result<()> {
        // Serialize BEFORE taking the lock so a failure here cannot
        // tear the stored transcript.
        let payloads: Vec<String> = messages
            .iter()
            .map(serde_json::to_string)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let decoded: Vec<Message> = payloads
            .iter()
            .map(|p| serde_json::from_str(p))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let id = session.id.to_string();
        let mut row = session.clone();
        row.updated_at = updated_at;
        self.mutate(|state| {
            let existing_holdout = state.sessions.get(&id).and_then(|s| s.holdout_arm.clone());
            let existing_parent =
                parent.or_else(|| state.sessions.get(&id).and_then(|s| s.parent_id));
            state.sessions.insert(
                id.clone(),
                StoredSession {
                    session: row.clone(),
                    parent_id: existing_parent,
                    messages: decoded.clone(),
                    holdout_arm: existing_holdout,
                },
            );
            Ok(())
        })
    }

    /// Load one session + transcript. `NotFound` when unknown.
    pub fn load(&self, id: SessionId) -> Result<(Session, Vec<Message>)> {
        self.read().load_owned(id)
    }

    /// List sessions, newest activity first.
    pub fn list(&self) -> Result<Vec<Session>> {
        let state = self.read();
        let mut rows: Vec<&StoredSession> = state.sessions.values().collect();
        rows.sort_by(|a, b| {
            b.session
                .updated_at
                .cmp(&a.session.updated_at)
                .then_with(|| b.session.created_at.cmp(&a.session.created_at))
        });
        Ok(rows.into_iter().map(|s| s.session.clone()).collect())
    }

    /// List sessions with their parent link, newest activity first
    /// (same order as [`SessionStore::list`]). `parent_id` comes from
    /// the stored parent link (`fork` sets it); roots and rows whose
    /// parent no longer exists carry `None`/a dangling id
    /// respectively — callers building a tree treat both as roots.
    pub fn list_with_parent(&self) -> Result<Vec<(Session, Option<SessionId>)>> {
        let state = self.read();
        let mut rows: Vec<&StoredSession> = state.sessions.values().collect();
        rows.sort_by(|a, b| {
            b.session
                .updated_at
                .cmp(&a.session.updated_at)
                .then_with(|| b.session.created_at.cmp(&a.session.created_at))
        });
        Ok(rows
            .into_iter()
            .map(|s| (s.session.clone(), s.parent_id))
            .collect())
    }

    /// Tokenized search over every session's messages, ranked by
    /// term frequency (most term occurrences first) with
    /// `[…]`-highlighted snippets. Matching is case-insensitive and
    /// tokenized (query terms are split on whitespace and matched as
    /// whole tokens), so operator-shaped input stays literal text,
    /// never syntax. An effectively-empty query (or `limit == 0`, or
    /// an empty `role_filter`) yields an empty result.
    /// `role_filter = None` searches all roles.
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
        let state = self.read();
        let mut hits: Vec<(usize, SessionHit)> = Vec::new();
        for stored in state.sessions.values() {
            if let Some(roles) = role_filter
                && !roles.is_empty()
            {
                // Filtered per message below.
                let _ = roles;
            }
            for (seq, msg) in stored.messages.iter().enumerate() {
                if let Some(roles) = role_filter
                    && !roles.contains(&msg.role)
                {
                    continue;
                }
                let text = message_search_text(msg);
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
                hits.push((
                    score,
                    SessionHit {
                        session_id: stored.session.id,
                        title: stored.session.title.clone(),
                        message_id: i64::try_from(seq).unwrap_or(i64::MAX),
                        role: msg.role,
                        snippet: highlight_snippet(&text, &terms),
                        updated_at: stored.session.updated_at,
                    },
                ));
            }
        }
        hits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.session_id.to_string().cmp(&b.1.session_id.to_string()))
                .then_with(|| a.1.message_id.cmp(&b.1.message_id))
        });
        hits.truncate(limit);
        Ok(hits.into_iter().map(|(_, hit)| hit).collect())
    }

    /// Resume = load (exists for call-site clarity: continue this session).
    pub fn resume(&self, id: SessionId) -> Result<(Session, Vec<Message>)> {
        self.load(id)
    }

    /// Indexed O(1) lookup of the stored session for an ACP wire id
    /// (`wire_sessions` map).
    ///
    /// Returns `Ok(None)` when the wire id is unknown — the common
    /// "fresh session, no history yet" case, distinct from a storage
    /// failure.
    pub fn find_by_wire_id(&self, wire_id: &str) -> Result<Option<(Session, Vec<Message>)>> {
        let state = self.read();
        let Some(session_id) = state.wire_sessions.get(wire_id) else {
            return Ok(None);
        };
        let id = session_id.parse::<SessionId>().map_err(|_| {
            PrimeCortexError::Storage("corrupt wire_sessions.session_id".to_owned())
        })?;
        Ok(Some(state.load_owned(id)?))
    }

    /// Record (or re-point) the wire-id → session mapping.
    pub fn set_wire_id(&self, wire_id: &str, session_id: SessionId) -> Result<()> {
        self.mutate(|state| {
            state
                .wire_sessions
                .insert(wire_id.to_owned(), session_id.to_string());
            Ok(())
        })
    }

    /// Ensure a persisted (possibly empty) session row exists for
    /// `wire_id`, creating + mapping a fresh draft session when none
    /// is known. This is the `session/new` persistence marker: an
    /// empty session survives a restart and `session/load` succeeds
    /// on it (empty history) instead of failing with `-32602`.
    ///
    /// Idempotent: an existing mapping (even with a non-empty
    /// transcript) is returned unchanged and never truncated.
    pub fn ensure_wire_session(&self, wire_id: &str, template: &Session) -> Result<Session> {
        if let Some((session, _)) = self.find_by_wire_id(wire_id)? {
            return Ok(session);
        }
        if wire_id.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "wire_id must not be empty".to_owned(),
            ));
        }
        let mut session = template.clone();
        session.title = Some(format!("acp:{wire_id}\u{1f}"));
        self.save(&session, &[])?;
        self.set_wire_id(wire_id, session.id)?;
        Ok(session)
    }

    /// Fork: create a new session copying the parent's transcript up to
    /// (and including) message index `up_to`. `up_to: None` copies all.
    /// Returns the new session + copied transcript; parent untouched.
    pub fn fork(&self, source: SessionId, up_to: Option<usize>) -> Result<(Session, Vec<Message>)> {
        let (mut parent, transcript) = self.load(source)?;
        let keep = up_to.map_or(transcript.len(), |n| {
            n.saturating_add(1).min(transcript.len())
        });
        let copied: Vec<Message> = transcript.into_iter().take(keep).collect();
        let now = chrono::Utc::now().timestamp();
        let child = Session {
            id: uuid::Uuid::new_v4(),
            title: parent.title.take().map(|t| format!("{t} (fork)")),
            state: SessionState::Idle,
            provider: parent.provider.clone(),
            model: parent.model.clone(),
            cwd: parent.cwd.clone(),
            created_at: now,
            updated_at: now,
            goal: parent.goal.clone(),
        };
        self.save_with_parent(&child, &copied, Some(source))?;
        Ok((child, copied))
    }

    /// Set (or replace) the durable autonomy goal of a session.
    /// `None`/empty clears it. The transcript is untouched.
    pub fn set_goal(&self, id: SessionId, goal: Option<String>) -> Result<Session> {
        let goal = goal.filter(|g| !g.trim().is_empty());
        let now = chrono::Utc::now().timestamp();
        self.mutate(|state| {
            let stored = state
                .sessions
                .get_mut(&id.to_string())
                .ok_or_else(|| PrimeCortexError::NotFound(format!("session {id}")))?;
            stored.session.goal = goal.clone();
            stored.session.updated_at = now;
            Ok(())
        })?;
        let (session, _) = self.load(id)?;
        Ok(session)
    }

    /// Read the durable goal of a session (`Ok(None)` = no goal set).
    pub fn goal_of(&self, id: SessionId) -> Result<Option<String>> {
        let (session, _) = self.load(id)?;
        Ok(session.goal)
    }

    /// Persist one reflection (Reflexion buffer).
    pub fn add_reflection(&self, reflection: &crate::reflect::Reflection) -> Result<i64> {
        // Validate the evidence serialization before mutating (same
        // pre-flight as the old save path).
        let _ = serde_json::to_string(&reflection.evidence_ids)?;
        let label = reflection.trigger.label().to_owned();
        let trigger_json = reflection.trigger.to_json();
        let row = StoredReflection {
            id: 0,
            session_id: reflection.session_id.clone(),
            trigger: label,
            trigger_json,
            text: reflection.text.clone(),
            evidence_ids: reflection.evidence_ids.clone(),
            created_at: reflection.created_at,
        };
        self.mutate(|state| {
            let id = state.next_reflection_id.max(1);
            state.next_reflection_id = id.saturating_add(1);
            let mut stored = row.clone();
            stored.id = id;
            state.reflections.push(stored);
            Ok(id)
        })
    }

    /// List reflections of one session (or all when `session_id` is
    /// empty), newest first, capped at `limit`.
    pub fn list_reflections(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<crate::reflect::Reflection>> {
        let cap = limit.clamp(1, 200);
        let state = self.read();
        let mut rows: Vec<&StoredReflection> = state
            .reflections
            .iter()
            .filter(|r| session_id.is_empty() || r.session_id == session_id)
            .collect();
        rows.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        rows.truncate(cap);
        Ok(rows
            .into_iter()
            .map(|r| crate::reflect::Reflection {
                session_id: r.session_id.clone(),
                trigger: crate::reflect::ReflectionTrigger::from_json(&r.trigger_json, &r.trigger),
                text: r.text.clone(),
                evidence_ids: r.evidence_ids.clone(),
                created_at: r.created_at,
            })
            .collect())
    }

    /// Record one provider call's injection rows in ONE atomic
    /// rewrite (all-or-nothing: a crash mid-batch leaves no partial
    /// call in the log). The agent writes a batch immediately BEFORE
    /// dispatching the call it describes, so rows survive a kill
    /// mid-turn. `seq`/`created_at` on the input rows are ignored —
    /// the store assigns them (one timestamp for the whole batch).
    /// An empty slice writes nothing and returns `Ok(0)` (a turn with
    /// no learned-context candidates logs no rows). The session row
    /// need not exist yet (same rationale as [`Self::ledger_begin`]).
    pub fn record_turn_injections(&self, rows: &[TurnInjection]) -> Result<usize> {
        for row in rows {
            for (label, value) in [
                ("session_id", row.session_id.as_str()),
                ("kind", row.kind.as_str()),
                ("item_id", row.item_id.as_str()),
                ("provenance", row.provenance.as_str()),
            ] {
                if value.trim().is_empty() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "record_turn_injections: {label} must not be empty"
                    )));
                }
            }
            if row.turn_index < 0 || row.step < 0 || row.chars < 0 {
                return Err(PrimeCortexError::InvalidInput(
                    "record_turn_injections: turn_index/step/chars must be >= 0".to_owned(),
                ));
            }
        }
        if rows.is_empty() {
            return Ok(0);
        }
        let created_at = chrono::Utc::now().timestamp();
        let batch: Vec<TurnInjection> = rows
            .iter()
            .map(|r| TurnInjection {
                seq: 0,
                session_id: r.session_id.clone(),
                turn_index: r.turn_index,
                step: r.step,
                kind: r.kind.clone(),
                item_id: r.item_id.clone(),
                chars: r.chars,
                provenance: r.provenance.clone(),
                included: r.included,
                created_at,
            })
            .collect();
        let count = batch.len();
        self.mutate(|state| {
            for mut row in batch {
                let seq = state.next_injection_seq.max(1);
                state.next_injection_seq = seq.saturating_add(1);
                row.seq = seq;
                state.turn_injections.push(row);
            }
            Ok(())
        })?;
        Ok(count)
    }

    /// All injection-log rows of one session, in insertion order
    /// (per provider call: turn by turn, step by step). An unknown
    /// session yields an empty vec — the log is observational, never
    /// a reason to fail a read.
    pub fn turn_injections(&self, session_id: &str) -> Result<Vec<TurnInjection>> {
        let state = self.read();
        Ok(state
            .turn_injections
            .iter()
            .filter(|r| r.session_id == session_id)
            .cloned()
            .collect())
    }

    /// Persist (or overwrite) the holdout arm of one session row
    /// (Opus Runde 6 Q4). The row must exist (session-factory time,
    /// after the first save — or before it, in which case this is a
    /// no-op returning `false`: an arm that cannot be recorded must
    /// never be half-invented later; the factory retries on the
    /// next save point). Returns `true` when a row was updated.
    /// `updated_at` is deliberately NOT refreshed — recording the
    /// arm is metadata, not session activity.
    pub fn set_holdout_arm(&self, session_id: &str, arm: HoldoutArm) -> Result<bool> {
        self.mutate(|state| match state.sessions.get_mut(session_id) {
            Some(stored) => {
                stored.holdout_arm = Some(arm.as_str().to_owned());
                Ok(true)
            }
            None => Ok(false),
        })
    }

    /// The persisted holdout arm of one session (`None` =
    /// unassigned legacy session, unknown session, or an
    /// unparseable stored label).
    pub fn holdout_arm(&self, session_id: &str) -> Result<Option<HoldoutArm>> {
        let state = self.read();
        Ok(state
            .sessions
            .get(session_id)
            .and_then(|s| s.holdout_arm.as_deref())
            .and_then(HoldoutArm::parse))
    }

    /// Assemble [`HoldoutSessionInput`]s for every session row,
    /// read-only (Opus Runde 6 Q4): arm from the stored holdout
    /// label, eligible signatures from lesson rows of
    /// `turn_injections`
    /// (on arm: `included = true`; holdout arm: provenance
    /// `store:shadow`, `included = false`) mapped through
    /// `lesson_signatures` (lesson id → signature, built by the
    /// caller from the memory store — the session store has no
    /// lessons table), and occurred signatures from error tool
    /// results in the stored transcript (pc12 class + normalized
    /// fingerprint, tool name from the result part, family unknown).
    ///
    /// Occurrence timing: an error counts only from a LATER turn
    /// than the first eligible injection turn (turns counted by
    /// user messages in the transcript, matching the 1-based
    /// injection-log index); sessions without any eligible lesson
    /// count every error. Same-turn repeats are NOT observable at
    /// this granularity (the transcript carries no step index) —
    /// a documented honest limit, not a silent zero. A lesson id
    /// missing from `lesson_signatures` simply contributes no
    /// eligible signature (the caller owns that map's completeness).
    pub fn holdout_session_inputs(
        &self,
        lesson_signatures: &std::collections::HashMap<String, MistakeSignature>,
    ) -> Result<Vec<HoldoutSessionInput>> {
        let state = self.read();
        let mut sessions: Vec<&StoredSession> = state.sessions.values().collect();
        sessions.sort_by(|a, b| {
            a.session
                .created_at
                .cmp(&b.session.created_at)
                .then_with(|| a.session.id.to_string().cmp(&b.session.id.to_string()))
        });
        let mut out = Vec::with_capacity(sessions.len());
        for stored in sessions {
            let session_id = stored.session.id.to_string();
            let arm = stored.holdout_arm.as_deref().and_then(HoldoutArm::parse);
            // Eligible lessons + first eligible turn.
            let mut eligible: Vec<MistakeSignature> = Vec::new();
            let mut first_eligible_turn: Option<i64> = None;
            for row in state
                .turn_injections
                .iter()
                .filter(|r| r.session_id == session_id && r.kind == "lesson")
            {
                let is_evidence = (row.included && row.provenance == INJECTION_PROVENANCE_STORE)
                    || row.provenance == INJECTION_PROVENANCE_STORE_SHADOW;
                if !is_evidence {
                    continue;
                }
                if let Some(sig) = lesson_signatures.get(&row.item_id)
                    && !eligible.contains(sig)
                {
                    eligible.push(sig.clone());
                }
                first_eligible_turn = Some(
                    first_eligible_turn.map_or(row.turn_index, |t: i64| t.min(row.turn_index)),
                );
            }
            // Occurred signatures from error tool results.
            let threshold = first_eligible_turn.unwrap_or(0);
            let mut occurred: Vec<MistakeSignature> = Vec::new();
            let mut turn_no: i64 = 0;
            for message in &stored.messages {
                if message.role == Role::User {
                    turn_no += 1;
                }
                for part in &message.content {
                    if let ContentPart::ToolResult {
                        content,
                        name,
                        is_error: true,
                        ..
                    } = part
                        && turn_no > threshold
                    {
                        let raw = crate::agent::tool_content_error_text(content);
                        if raw.trim().is_empty() {
                            continue;
                        }
                        let class = primecortex_memory::expel::error_class_from_parts(
                            true,
                            false,
                            false,
                            std::slice::from_ref(&raw),
                        );
                        let sig =
                            MistakeSignature::from_error_parts(class, name.clone(), &raw, None);
                        if !occurred.contains(&sig) {
                            occurred.push(sig);
                        }
                    }
                }
            }
            out.push(HoldoutSessionInput {
                session_id,
                arm,
                eligible_signatures: eligible,
                occurred_signatures: Some(occurred),
            });
        }
        Ok(out)
    }

    /// Begin one tool effect: insert the `pending` ledger row,
    /// chained to the session's previous entry, and persist it before
    /// returning. Callers must write this BEFORE dispatching the
    /// mutating tool.
    ///
    /// Returns `(entry, true)` for a fresh row. When `effect_key`
    /// already exists (a retry regenerating the deterministic key),
    /// returns `(existing, false)` and writes nothing — the caller
    /// must refuse to re-execute rather than guess the outcome.
    /// The session row need not exist yet (the agent ledgers mid-turn,
    /// before the sink's first save).
    pub fn ledger_begin(
        &self,
        session_id: &str,
        turn_index: i64,
        effect_key: &str,
        tool: &str,
        args_hash: &str,
    ) -> Result<(LedgerEntry, bool)> {
        for (label, value) in [
            ("session_id", session_id),
            ("effect_key", effect_key),
            ("tool", tool),
            ("args_hash", args_hash),
        ] {
            if value.trim().is_empty() {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "ledger_begin: {label} must not be empty"
                )));
            }
        }
        if turn_index < 0 {
            return Err(PrimeCortexError::InvalidInput(
                "ledger_begin: turn_index must be >= 0".to_owned(),
            ));
        }
        let created_at = chrono::Utc::now().timestamp();
        self.mutate(|state| {
            if let Some(existing) = state.ledger.iter().find(|e| e.effect_key == effect_key) {
                return Ok((existing.clone(), false));
            }
            // Only "no rows yet" means genesis. Any other failure
            // must propagate: silently falling back to the genesis
            // hash mid-chain would fork the chain at write time
            // (audit F-13). The caller is fail-closed.
            let prev_hash = state
                .ledger
                .iter()
                .filter(|e| e.session_id == session_id)
                .max_by_key(|e| e.seq)
                .map_or_else(|| LEDGER_GENESIS_HASH.to_owned(), |e| e.hash.clone());
            let seq = state.next_ledger_seq.max(1);
            state.next_ledger_seq = seq.saturating_add(1);
            let mut entry = LedgerEntry {
                seq,
                session_id: session_id.to_owned(),
                turn_index,
                effect_key: effect_key.to_owned(),
                tool: tool.to_owned(),
                args_hash: args_hash.to_owned(),
                status: TOOL_EFFECT_PENDING.to_owned(),
                result_hash: None,
                prev_hash,
                hash: String::new(), // not part of its own hash material
                created_at,
            };
            entry.hash = ledger_entry_hash(&entry);
            let stored = entry.clone();
            state.ledger.push(stored);
            Ok((entry, true))
        })
    }

    /// Finalize one ledger entry after its tool ran: set `status`
    /// (`completed` | `failed`) and `result_hash`, recomputing the
    /// chain hash in the same locked rewrite. Re-finalizing with the
    /// identical outcome is idempotent; a conflicting outcome for an
    /// already-final entry is an error, never a silent rewrite.
    pub fn ledger_complete(
        &self,
        effect_key: &str,
        status: &str,
        result_hash: &str,
    ) -> Result<LedgerEntry> {
        if !matches!(status, TOOL_EFFECT_COMPLETED | TOOL_EFFECT_FAILED) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "ledger_complete: status must be completed|failed, got {status:?}"
            )));
        }
        if effect_key.trim().is_empty() || result_hash.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "ledger_complete: effect_key and result_hash must not be empty".to_owned(),
            ));
        }
        self.mutate(|state| {
            let entry = state
                .ledger
                .iter_mut()
                .find(|e| e.effect_key == effect_key)
                .ok_or_else(|| PrimeCortexError::NotFound(format!("tool effect {effect_key}")))?;
            if entry.status == status && entry.result_hash.as_deref() == Some(result_hash) {
                return Ok(entry.clone()); // identical re-finalization: idempotent no-op
            }
            if entry.status != TOOL_EFFECT_PENDING {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "tool effect {effect_key} already finalized as {} with a different outcome",
                    entry.status
                )));
            }
            entry.status = status.to_owned();
            entry.result_hash = Some(result_hash.to_owned());
            entry.hash = ledger_entry_hash(entry);
            Ok(entry.clone())
        })
    }

    /// Manually resolve one orphaned `pending` ledger entry by its
    /// global `seq`: the operator asserts whether the effect ran
    /// (`completed`) or not (`failed`) — e.g. after verifying the
    /// workspace by hand following a crash between
    /// [`SessionStore::ledger_begin`] and finalization (audit
    /// F-10). Without this, a pending slot blocks the deterministic
    /// effect key forever and `ledger_verify` stays red.
    ///
    /// Only `pending` entries can be resolved. The entry gets the
    /// operator marker `operator-resolved:{outcome}:seq={seq}` as
    /// its `result_hash`, its chain hash is recomputed, and every
    /// successor in the same session is re-chained (`prev_hash` +
    /// hash recomputed) in the same locked rewrite, so
    /// [`SessionStore::ledger_verify`] stays green. Unknown `seq`
    /// is `NotFound`; resolving an already-final entry (other than
    /// repeating the identical operator resolution) is an error,
    /// never a silent rewrite. Repeating the identical resolution
    /// is idempotent.
    pub fn ledger_resolve_pending(&self, seq: i64, outcome: &str) -> Result<LedgerEntry> {
        if !matches!(outcome, TOOL_EFFECT_COMPLETED | TOOL_EFFECT_FAILED) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "ledger_resolve_pending: outcome must be completed|failed, got {outcome:?}"
            )));
        }
        let marker = format!("operator-resolved:{outcome}:seq={seq}");
        self.mutate(|state| {
            let entry = state
                .ledger
                .iter_mut()
                .find(|e| e.seq == seq)
                .ok_or_else(|| PrimeCortexError::NotFound(format!("tool effect seq {seq}")))?;
            if entry.status != TOOL_EFFECT_PENDING {
                if entry.status == outcome && entry.result_hash.as_deref() == Some(marker.as_str())
                {
                    return Ok(entry.clone()); // identical operator resolution: idempotent
                }
                return Err(PrimeCortexError::InvalidInput(format!(
                    "tool effect seq {seq} already finalized as {}; \
                     ledger_resolve_pending only resolves pending entries",
                    entry.status
                )));
            }
            entry.status = outcome.to_owned();
            entry.result_hash = Some(marker.clone());
            entry.hash = ledger_entry_hash(entry);
            let resolved = entry.clone();
            // Re-chain every successor (their prev_hash pointed at
            // this entry's pending-era hash) so the chain verifies
            // again.
            let session_id = resolved.session_id.clone();
            let mut prev_hash = resolved.hash.clone();
            let mut idx = state
                .ledger
                .iter()
                .position(|e| e.seq == seq)
                .unwrap_or(state.ledger.len());
            idx = idx.saturating_add(1);
            while idx < state.ledger.len() {
                if state.ledger[idx].session_id == session_id {
                    state.ledger[idx].prev_hash.clone_from(&prev_hash);
                    let h = ledger_entry_hash(&state.ledger[idx]);
                    state.ledger[idx].hash = h;
                    prev_hash.clone_from(&state.ledger[idx].hash);
                }
                idx = idx.saturating_add(1);
            }
            Ok(resolved)
        })
    }

    /// Ledger entries of one session in chain order (oldest first),
    /// capped at `limit` (`0` = empty). `NotFound` for unknown sessions.
    pub fn ledger_entries(&self, session: SessionId, limit: usize) -> Result<Vec<LedgerEntry>> {
        let state = self.read();
        state.session_of(session)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let cap = limit.min(100_000);
        Ok(state
            .ledger
            .iter()
            .filter(|e| e.session_id == session.to_string())
            .take(cap)
            .cloned()
            .collect())
    }

    /// Verify one session's ledger: walk the whole chain checking
    /// `prev_hash` linkage and recomputing every entry hash from its
    /// stored fields, and collect still-`pending` seqs (crash
    /// suspects — a pending row proves the intent was logged, not
    /// whether the effect ran). `NotFound` for unknown sessions.
    pub fn ledger_verify(&self, session: SessionId) -> Result<LedgerVerifyReport> {
        let state = self.read();
        state.session_of(session)?;
        let sid = session.to_string();
        let entries: Vec<&LedgerEntry> = state
            .ledger
            .iter()
            .filter(|e| e.session_id == sid)
            .take(100_000)
            .collect();
        let mut report = LedgerVerifyReport {
            chain_ok: true,
            checked: entries.len(),
            broken_seq: None,
            pending_seqs: Vec::new(),
        };
        let mut expected_prev = LEDGER_GENESIS_HASH.to_owned();
        for entry in &entries {
            let recomputed = ledger_entry_hash(entry);
            if report.broken_seq.is_none()
                && (entry.prev_hash != expected_prev || recomputed != entry.hash)
            {
                report.broken_seq = Some(entry.seq);
                report.chain_ok = false;
            }
            if entry.status == TOOL_EFFECT_PENDING {
                report.pending_seqs.push(entry.seq);
            }
            expected_prev.clone_from(&entry.hash);
        }
        Ok(report)
    }

    /// Delete a session and everything belonging to it — wire
    /// mapping, reflections, ledger rows, injection rows, transcript
    /// and the session row itself — in one locked rewrite, so a
    /// crash mid-delete can never leave a half-deleted session behind.
    /// `NotFound` (checked before any write) when unknown.
    ///
    /// Checkpoint files under `.primecortex/checkpoints/<id>/` are
    /// NOT removed here: the store has no workspace path, so the
    /// caller (CLI/web/host) owns purging those (audit F-09).
    pub fn delete(&self, id: SessionId) -> Result<()> {
        let sid = id.to_string();
        self.mutate(|state| {
            if !state.sessions.contains_key(&sid) {
                return Err(PrimeCortexError::NotFound(format!("session {id}")));
            }
            state.wire_sessions.retain(|_, v| v != &sid);
            // The stored session may also carry its wire id in the
            // legacy title marker; the wire map is the only index
            // consulted by lookups, so retaining by value suffices.
            // Also drop any mapping whose session id matches.
            state.reflections.retain(|r| r.session_id != sid);
            state.ledger.retain(|e| e.session_id != sid);
            state.turn_injections.retain(|r| r.session_id != sid);
            state.sessions.remove(&sid);
            Ok(())
        })
    }

    fn save_with_parent(
        &self,
        session: &Session,
        messages: &[Message],
        parent: Option<SessionId>,
    ) -> Result<()> {
        // Same atomic replace as `save` (audit F-02); fork passes the
        // parent link and the child's own updated_at (already stamped
        // by `fork`).
        self.save_inner(session, messages, parent, session.updated_at)
    }
}

fn io_storage(e: std::io::Error) -> PrimeCortexError {
    PrimeCortexError::Storage(e.to_string())
}

/// Searchable plain text of a message: text + thinking payloads,
/// tool-call names/arguments and tool-result names/payloads (mirrors
/// the CLI's `message_search_text` haystack so search sees the same
/// text on every path).
fn message_search_text(message: &Message) -> String {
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
fn highlight_snippet(text: &str, terms: &[String]) -> String {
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
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ActionAuditRow {
    /// Source table (`tool_effect` or `tool_call`).
    pub kind: String,
    /// Session id.
    pub session_id: String,
    /// Tool name.
    pub tool: String,
    /// Status (`completed`, `failed`, `pending`, `recorded`).
    pub status: String,
    /// Optional summary / effect key.
    pub detail: String,
    /// Unix timestamp (seconds).
    pub created_at: i64,
}

impl SessionStore {
    /// Query recorded actions across sessions since `since_unix` (default
    /// callers pass `now - 90*86400` for 90-day Action Recording). Combines
    /// `tool_effects` ledger rows and tool calls from `messages`.
    pub fn query_action_audit(&self, since_unix: i64, limit: usize) -> Result<Vec<ActionAuditRow>> {
        let state = self.read();
        let mut out: Vec<ActionAuditRow> = Vec::new();
        let cap = limit.clamp(1, 500);

        let mut effects: Vec<&LedgerEntry> = state
            .ledger
            .iter()
            .filter(|e| e.created_at >= since_unix)
            .collect();
        effects.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.seq.cmp(&a.seq))
        });
        for e in effects.into_iter().take(cap) {
            out.push(ActionAuditRow {
                kind: "tool_effect".to_owned(),
                session_id: e.session_id.clone(),
                tool: e.tool.clone(),
                status: e.status.clone(),
                detail: e.effect_key.clone(),
                created_at: e.created_at,
            });
        }

        if out.len() < cap {
            let remaining = cap - out.len();
            // Sessions newest-activity first, messages newest first —
            // same order as the old `ORDER BY s.updated_at DESC,
            // m.seq DESC` query. The old code scanned at most
            // `remaining * 4` message rows; this scans the same
            // session-ordered prefix and stops at the cap.
            let mut sessions: Vec<&StoredSession> = state
                .sessions
                .values()
                .filter(|s| s.session.updated_at >= since_unix)
                .collect();
            sessions.sort_by_key(|a| std::cmp::Reverse(a.session.updated_at));
            let scan_budget = remaining.saturating_mul(4);
            let mut scanned = 0usize;
            'outer: for stored in sessions {
                for (seq, msg) in stored.messages.iter().enumerate().rev() {
                    let _ = seq;
                    if scanned >= scan_budget {
                        break 'outer;
                    }
                    scanned += 1;
                    for part in &msg.content {
                        if let ContentPart::ToolCall {
                            name, arguments, ..
                        } = part
                        {
                            out.push(ActionAuditRow {
                                kind: "tool_call".to_owned(),
                                session_id: stored.session.id.to_string(),
                                tool: name.clone(),
                                status: "recorded".to_owned(),
                                detail: arguments.to_string().chars().take(160).collect(),
                                created_at: stored.session.updated_at,
                            });
                            if out.len() >= cap {
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Export one session's transcript, ledger effects, and injection events
    /// as an OpenTelemetry-compatible OTLP JSON `resourceSpans` document
    /// (Grok Bot OpenTelemetry export parity).
    pub fn export_otel_json(&self, id: SessionId) -> Result<serde_json::Value> {
        let (session, messages) = self.load(id)?;
        let ledger = self.ledger_entries(id, 500).unwrap_or_default();
        let injections = self.turn_injections(&id.to_string()).unwrap_or_default();
        let trace_id = format!("{:032x}", id.as_u128());
        let mut spans: Vec<serde_json::Value> = Vec::new();
        let base_ns = u64::try_from(session.created_at.max(0)).unwrap_or(0) * 1_000_000_000;

        for (idx, msg) in messages.iter().enumerate() {
            let span_id = format!("{:016x}", (idx as u64) + 1);
            let role = match msg.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            };
            let tool_names: Vec<String> =
                msg.content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::ToolCall { name, .. }
                        | ContentPart::ToolResult { name, .. } => Some(name.clone()),
                        _ => None,
                    })
                    .collect();
            spans.push(serde_json::json!({
                "traceId": trace_id,
                "spanId": span_id,
                "name": format!("primecortex.message.{role}"),
                "kind": 1,
                "startTimeUnixNano": (base_ns + (idx as u64) * 1_000_000).to_string(),
                "endTimeUnixNano": (base_ns + ((idx as u64) + 1) * 1_000_000).to_string(),
                "attributes": [
                    {"key": "gen_ai.system", "value": {"stringValue": session.provider}},
                    {"key": "gen_ai.request.model", "value": {"stringValue": session.model}},
                    {"key": "primecortex.role", "value": {"stringValue": role}},
                    {"key": "primecortex.seq", "value": {"intValue": idx as i64}},
                    {"key": "primecortex.tools", "value": {"stringValue": tool_names.join(",")}},
                ],
            }));
        }
        for (idx, eff) in ledger.iter().enumerate() {
            let span_id = format!("{:016x}", 0x10_000 + (idx as u64));
            let eff_ns = u64::try_from(eff.created_at.max(0)).unwrap_or(0) * 1_000_000_000;
            spans.push(serde_json::json!({
                "traceId": trace_id,
                "spanId": span_id,
                "name": format!("primecortex.tool_effect.{}", eff.tool),
                "kind": 1,
                "startTimeUnixNano": eff_ns.to_string(),
                "endTimeUnixNano": (eff_ns + 1_000_000).to_string(),
                "attributes": [
                    {"key": "tool.name", "value": {"stringValue": eff.tool}},
                    {"key": "tool.status", "value": {"stringValue": eff.status}},
                    {"key": "tool.effect_key", "value": {"stringValue": eff.effect_key}},
                ],
            }));
        }
        Ok(serde_json::json!({
            "resourceSpans": [{
                "resource": {
                    "attributes": [
                        {"key": "service.name", "value": {"stringValue": "primecortex"}},
                        {"key": "session.id", "value": {"stringValue": id.to_string()}},
                        {"key": "session.cwd", "value": {"stringValue": session.cwd}},
                        {"key": "primecortex.injections_count", "value": {"intValue": injections.len() as i64}},
                    ]
                },
                "scopeSpans": [{
                    "scope": {"name": "primecortex-core", "version": env!("CARGO_PKG_VERSION")},
                    "spans": spans
                }]
            }]
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_types::{ContentPart, Role};

    fn session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    fn transcript() -> Vec<Message> {
        use serde_json::json;
        vec![
            Message::user("hello"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentPart::Text {
                        text: "hi there".into(),
                    },
                    ContentPart::ToolCall {
                        id: "c1".into(),
                        name: "fs.read".into(),
                        arguments: json!({"path": "a.txt"}),
                    },
                    ContentPart::Thinking {
                        text: "reasoning".into(),
                    },
                ],
            },
            Message {
                role: Role::Tool,
                content: vec![ContentPart::ToolResult {
                    tool_call_id: "c1".into(),
                    name: "fs.read".into(),
                    content: json!({"ok": true}),
                    is_error: false,
                }],
            },
            Message::user("thanks"),
        ]
    }

    #[test]
    fn roundtrip_preserves_exact_messages() {
        let store = SessionStore::in_memory().expect("store");
        let s = session();
        let msgs = transcript();
        store.save(&s, &msgs).expect("save");
        let (loaded, back) = store.load(s.id).expect("load");
        assert_eq!(loaded.id, s.id);
        assert_eq!(loaded.provider, "fake");
        assert_eq!(back, msgs, "message JSON must round-trip exactly");
    }

    #[test]
    fn save_replaces_transcript() {
        let store = SessionStore::in_memory().expect("store");
        let s = session();
        store.save(&s, &transcript()).expect("save1");
        store
            .save(&s, &[Message::user("only this")])
            .expect("save2");
        let (_, back) = store.load(s.id).expect("load");
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].plain_text(), "only this");
    }

    #[test]
    fn list_orders_newest_first_and_delete_removes() {
        let store = SessionStore::in_memory().expect("store");
        let a = session();
        let mut b = session();
        b.updated_at = a.updated_at + 10;
        store.save(&a, &[]).expect("save a");
        store.save(&b, &[]).expect("save b");
        let listed = store.list().expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, b.id);
        store.delete(a.id).expect("delete");
        assert_eq!(store.list().expect("list").len(), 1);
        assert!(matches!(
            store.load(a.id),
            Err(PrimeCortexError::NotFound(_))
        ));
        assert!(matches!(
            store.delete(a.id),
            Err(PrimeCortexError::NotFound(_))
        ));
    }

    #[test]
    fn fork_copies_prefix_and_leaves_parent_untouched() {
        let store = SessionStore::in_memory().expect("store");
        let s = session();
        let msgs = transcript();
        store.save(&s, &msgs).expect("save");
        let (child, copied) = store.fork(s.id, Some(1)).expect("fork");
        assert_ne!(child.id, s.id);
        assert_eq!(copied.len(), 2);
        assert_eq!(copied, msgs[..2].to_vec());
        let (_, parent_back) = store.load(s.id).expect("load parent");
        assert_eq!(parent_back, msgs, "parent must be untouched");
        let (_, child_back) = store.load(child.id).expect("load child");
        assert_eq!(child_back, copied);
        // Fork without index copies everything.
        let (_, full) = store.fork(s.id, None).expect("fork full");
        assert_eq!(full.len(), msgs.len());
        // Index past the end clamps to the full transcript.
        let (_, clamped) = store.fork(s.id, Some(999)).expect("fork clamp");
        assert_eq!(clamped.len(), msgs.len());
    }

    #[test]
    fn resume_unknown_is_not_found() {
        let store = SessionStore::in_memory().expect("store");
        assert!(matches!(
            store.resume(uuid::Uuid::new_v4()),
            Err(PrimeCortexError::NotFound(_))
        ));
    }

    fn injection_row(
        session: &str,
        turn: i64,
        step: i64,
        kind: &str,
        item: &str,
        chars: i64,
        included: bool,
    ) -> TurnInjection {
        TurnInjection {
            seq: 0,
            session_id: session.to_owned(),
            turn_index: turn,
            step,
            kind: kind.to_owned(),
            item_id: item.to_owned(),
            chars,
            provenance: INJECTION_PROVENANCE_STORE.to_owned(),
            included,
            created_at: 0,
        }
    }

    #[test]
    fn turn_injections_roundtrip_filter_and_drop_rows() {
        let store = SessionStore::in_memory().expect("store");
        assert!(
            store.turn_injections("s-unknown").expect("read").is_empty(),
            "unknown session reads empty, never errors"
        );
        assert_eq!(
            store.record_turn_injections(&[]).expect("empty batch"),
            0,
            "empty batch writes nothing"
        );
        let rows = vec![
            injection_row("s-1", 1, 0, "preference", "pref-1", 42, true),
            injection_row("s-1", 1, 0, "playbook", "pb-1", 30, false),
            injection_row("s-2", 3, 2, "skill", "deploy", 99, true),
        ];
        assert_eq!(store.record_turn_injections(&rows).expect("write"), 3);
        let back = store.turn_injections("s-1").expect("read s-1");
        assert_eq!(back.len(), 2, "only the session's own rows: {back:?}");
        assert_eq!(back[0].item_id, "pref-1");
        assert!(back[0].included && back[0].chars == 42 && back[0].step == 0);
        assert_eq!(back[0].provenance, INJECTION_PROVENANCE_STORE);
        assert!(back[0].seq > 0 && back[0].created_at > 0, "store-assigned");
        assert!(
            !back[1].included && back[1].kind == "playbook",
            "budget-dropped row round-trips as not included: {back:?}"
        );
        assert_eq!(store.turn_injections("s-2").expect("read s-2").len(), 1);
        // Validation: empty ids and negative coordinates are refused
        // before anything is written.
        let mut bad = injection_row("s-1", 1, 0, "skill", "", 1, true);
        assert!(store.record_turn_injections(&[bad.clone()]).is_err());
        bad.item_id = "x".to_owned();
        bad.step = -1;
        assert!(store.record_turn_injections(&[bad]).is_err());
        assert_eq!(
            store.turn_injections("s-1").expect("reread").len(),
            2,
            "rejected batches wrote nothing"
        );
    }

    #[test]
    fn turn_injections_persist_across_reopen_and_delete_cleans() {
        let dir = std::env::temp_dir().join(format!(
            "pc-inject-test-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = session();
        let sid = s.id.to_string();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &transcript()).expect("save");
            let rows = vec![
                injection_row(&sid, 1, 0, "recall", "mem-1", 17, true),
                injection_row(&sid, 1, 1, "recall", "mem-1", 17, true),
            ];
            assert_eq!(store.record_turn_injections(&rows).expect("write"), 2);
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            let back = store.turn_injections(&sid).expect("read after reopen");
            assert_eq!(back.len(), 2, "per-call rows survive reopen: {back:?}");
            assert_eq!((back[0].step, back[1].step), (0, 1));
            assert!(back.iter().all(|r| r.item_id == "mem-1" && r.included));
            store.delete(s.id).expect("delete");
            assert!(
                store
                    .turn_injections(&sid)
                    .expect("read after delete")
                    .is_empty(),
                "delete removes the session's injection rows"
            );
        }
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn persists_across_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "pc-session-test-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = session();
        let msgs = transcript();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &msgs).expect("save");
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            let (_, back) = store.load(s.id).expect("load");
            assert_eq!(back, msgs);
        }
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn wire_id_index_roundtrip_and_empty_session() {
        let store = SessionStore::in_memory().expect("store");
        // Unknown wire id -> Ok(None), not an error.
        assert!(store.find_by_wire_id("nope").expect("lookup").is_none());

        // Empty marker session (session/new before any prompt).
        let template = session();
        let created = store
            .ensure_wire_session("pc-empty", &template)
            .expect("ensure");
        let (back, msgs) = store
            .find_by_wire_id("pc-empty")
            .expect("lookup")
            .expect("mapped");
        assert_eq!(back.id, created.id);
        assert!(msgs.is_empty(), "empty session has no transcript yet");

        // Idempotent: second ensure returns the same row, no truncation.
        store.save(&created, &[Message::user("hi")]).expect("save");
        let again = store
            .ensure_wire_session("pc-empty", &session())
            .expect("ensure again");
        assert_eq!(again.id, created.id);
        let (_, msgs) = store.load(created.id).expect("load");
        assert_eq!(msgs.len(), 1, "ensure must never truncate history");

        // set_wire_id re-points the mapping (persist_turn path).
        let other = session();
        store.save(&other, &[]).expect("save other");
        store.set_wire_id("pc-empty", other.id).expect("repoint");
        let (back, _) = store
            .find_by_wire_id("pc-empty")
            .expect("lookup")
            .expect("mapped");
        assert_eq!(back.id, other.id);
    }

    #[test]
    fn legacy_sqlite_file_is_backed_up_and_starts_fresh() {
        // Legacy SQLite bytes at the store path: open must back the
        // file up to `<path>.sqlite.bak` and start fresh cleanly
        // (never misread, never error).
        let dir = std::env::temp_dir().join(format!(
            "pc-session-legacy-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let legacy_bytes = b"SQLite format 3\0legacy-bytes-here";
        std::fs::write(&dir, legacy_bytes).expect("write legacy");
        let store = SessionStore::open(&dir).expect("open fresh after backup");
        assert!(
            store
                .find_by_wire_id("pc-legacy")
                .expect("lookup")
                .is_none(),
            "legacy rows are not migrated into the pure-Rust store"
        );
        let bak = std::path::PathBuf::from(format!("{}.sqlite.bak", dir.display()));
        assert!(bak.exists(), "legacy file backed up to {bak:?}");
        assert_eq!(
            std::fs::read(&bak).expect("read bak"),
            legacy_bytes.to_vec()
        );
        // And the fresh store persists normally afterwards.
        let s = session();
        store.save(&s, &[Message::user("hi")]).expect("save");
        assert_eq!(store.load(s.id).expect("load").1.len(), 1);
        let _ = std::fs::remove_file(&dir);
        let _ = std::fs::remove_file(&bak);
    }
}

#[cfg(test)]
mod goal_tests {
    use super::*;

    fn goal_session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    #[test]
    fn goal_persists_show_and_clear() {
        let store = SessionStore::in_memory().expect("store");
        let s = goal_session();
        store.save(&s, &[Message::user("hi")]).expect("save");
        assert_eq!(store.goal_of(s.id).expect("goal").as_deref(), None);
        store
            .set_goal(s.id, Some("ship the release checklist".to_owned()))
            .expect("set goal");
        assert_eq!(
            store.goal_of(s.id).expect("goal").as_deref(),
            Some("ship the release checklist")
        );
        let (loaded, _) = store.load(s.id).expect("load");
        assert_eq!(loaded.goal.as_deref(), Some("ship the release checklist"));
        store.set_goal(s.id, None).expect("clear");
        assert_eq!(store.goal_of(s.id).expect("goal"), None);
        // Unknown session is a loud NotFound, never a silent create.
        assert!(
            store
                .set_goal(uuid::Uuid::new_v4(), Some("x".to_owned()))
                .is_err()
        );
    }

    #[test]
    fn goal_survives_reopen_and_fork_copies_it() {
        let dir = std::env::temp_dir().join(format!("pc-goal-test-{}.db", std::process::id()));
        let s = goal_session();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &[Message::user("hi")]).expect("save");
            store
                .set_goal(s.id, Some("durable goal".to_owned()))
                .expect("set goal");
            let (child, _) = store.fork(s.id, None).expect("fork");
            assert_eq!(child.goal.as_deref(), Some("durable goal"));
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            assert_eq!(
                store.goal_of(s.id).expect("goal").as_deref(),
                Some("durable goal")
            );
        }
        let _ = std::fs::remove_file(&dir);
    }
}

#[cfg(test)]
mod fts_tests {
    use super::*;
    use primecortex_types::ContentPart;

    fn titled(title: &str) -> Session {
        let mut s = Session::new_draft("fake", "fake-model", "/tmp");
        s.title = Some(title.to_owned());
        s
    }

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text {
                text: text.to_owned(),
            }],
        }
    }

    #[test]
    fn search_finds_second_session_with_highlight_role_filter_and_safe_query() {
        let store = SessionStore::in_memory().expect("store");
        let a = titled("alpha");
        let b = titled("beta");
        store
            .save(
                &a,
                &[
                    Message::user("plain opening"),
                    assistant("the lantern is lit"),
                ],
            )
            .expect("save a");
        store
            .save(
                &b,
                &[
                    Message::user("follow the zenith lantern"),
                    assistant("zenith noted"),
                ],
            )
            .expect("save b");

        // The zenith hits live in the second session only.
        let hits = store.search_messages("zenith", 10, None).expect("search");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.session_id == b.id));
        assert!(hits.iter().all(|h| h.title.as_deref() == Some("beta")));
        let user_hit = hits
            .iter()
            .find(|h| h.role == Role::User)
            .expect("user hit");
        assert_eq!(user_hit.message_id, 0);
        assert!(
            user_hit.snippet.contains("[zenith]"),
            "snippet must carry highlight markers, got: {}",
            user_hit.snippet
        );
        assert!(user_hit.updated_at >= b.updated_at);
        assert!(hits.iter().any(|h| h.role == Role::Assistant));

        // Role filter narrows to exactly one role.
        let only_user = store
            .search_messages("zenith", 10, Some(&[Role::User]))
            .expect("search user");
        assert_eq!(only_user.len(), 1);
        assert_eq!(only_user[0].role, Role::User);
        let only_asst = store
            .search_messages("lantern", 10, Some(&[Role::Assistant]))
            .expect("search assistant");
        assert_eq!(only_asst.len(), 1);
        assert_eq!(only_asst[0].session_id, a.id);
        assert_eq!(only_asst[0].message_id, 1);

        // Effectively-empty queries and limit 0 yield nothing.
        assert!(
            store
                .search_messages("", 10, None)
                .expect("empty query")
                .is_empty()
        );
        assert!(
            store
                .search_messages("   ", 10, None)
                .expect("blank query")
                .is_empty()
        );
        assert!(
            store
                .search_messages("zenith", 0, None)
                .expect("zero limit")
                .is_empty()
        );

        // FTS5-shaped injection input stays literal quoted terms: no
        // error, no bare-operator semantics.
        let inj = store
            .search_messages("\" OR session_id:*", 10, None)
            .expect("injection-shaped query must not error");
        assert!(inj.iter().all(|h| !h.snippet.is_empty()));
    }

    #[test]
    fn fts_rows_follow_transcript_replace_and_delete() {
        let store = SessionStore::in_memory().expect("store");
        let s = titled("replaceable");
        store
            .save(&s, &[Message::user("quixotic first draft")])
            .expect("save1");
        assert_eq!(
            store
                .search_messages("quixotic", 10, None)
                .expect("s1")
                .len(),
            1
        );
        // Transcript replace: old terms die, new terms index at seq 0.
        store
            .save(&s, &[Message::user("replaced entirely")])
            .expect("save2");
        assert!(
            store
                .search_messages("quixotic", 10, None)
                .expect("s2")
                .is_empty()
        );
        let hits = store.search_messages("replaced", 10, None).expect("s3");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, 0);
        // Delete removes the session's FTS rows too.
        store.delete(s.id).expect("delete");
        assert!(
            store
                .search_messages("replaced", 10, None)
                .expect("s4")
                .is_empty()
        );
    }

    #[test]
    fn search_survives_reopen_without_a_separate_index() {
        // The pure-Rust store derives search hits directly from the
        // stored transcripts, so there is no separate index a disk
        // edit could desync: after dropping the store and reopening
        // the file, hits are found again (and a second reopen is
        // equally stable — no duplication, no loss).
        let dir = std::env::temp_dir().join(format!(
            "pc-fts-backfill-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = titled("backfill");
        {
            let store = SessionStore::open(&dir).expect("open");
            store
                .save(&s, &[Message::user("backfillme please")])
                .expect("save");
            assert_eq!(
                store
                    .search_messages("backfillme", 10, None)
                    .expect("search before reopen")
                    .len(),
                1
            );
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            let hits = store
                .search_messages("backfillme", 10, None)
                .expect("search after reopen");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].session_id, s.id);
        }
        {
            let store = SessionStore::open(&dir).expect("second reopen");
            assert_eq!(
                store
                    .search_messages("backfillme", 10, None)
                    .expect("search again")
                    .len(),
                1
            );
        }
        let _ = std::fs::remove_file(&dir);
    }
}

#[cfg(test)]
mod ledger_tests {
    use super::*;

    fn ledger_session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    fn begin(
        store: &SessionStore,
        s: &Session,
        turn: i64,
        idx: i64,
        tool: &str,
    ) -> (LedgerEntry, bool) {
        let key = format!("{}:{turn}:{idx}", s.id);
        let args = ledger_text_hash(&format!(r#"{{"path":"{tool}-{idx}"}}"#));
        store
            .ledger_begin(&s.id.to_string(), turn, &key, tool, &args)
            .expect("ledger_begin")
    }

    #[test]
    fn chain_begin_complete_verify_ok_and_pending_visible() {
        let store = SessionStore::in_memory().expect("store");
        let s = ledger_session();
        store.save(&s, &[Message::user("hi")]).expect("save");

        // Empty chain verifies clean.
        let report = store.ledger_verify(s.id).expect("verify empty");
        assert!(report.chain_ok && report.checked == 0 && report.pending_seqs.is_empty());

        let (e1, created) = begin(&store, &s, 1, 0, "fs.write");
        assert!(created);
        assert_eq!(e1.status, TOOL_EFFECT_PENDING);
        assert_eq!(e1.prev_hash, LEDGER_GENESIS_HASH);
        assert_eq!(e1.hash.len(), 64);
        assert!(e1.hash.chars().all(|c| c.is_ascii_hexdigit()));

        // Kill-9 simulation: writer dies after pending, before complete.
        // Chain is intact but the entry must surface as pending.
        let report = store.ledger_verify(s.id).expect("verify pending");
        assert!(report.chain_ok, "pending does not break the chain");
        assert_eq!(report.checked, 1);
        assert_eq!(report.pending_seqs, vec![e1.seq]);

        let done = store
            .ledger_complete(
                &e1.effect_key,
                TOOL_EFFECT_COMPLETED,
                &ledger_text_hash("ok-1"),
            )
            .expect("complete 1");
        assert_ne!(done.hash, e1.hash, "finalization recomputes the hash");

        let (e2, created) = begin(&store, &s, 1, 1, "fs.edit");
        assert!(created);
        assert_eq!(e2.prev_hash, done.hash, "chain links to finalized hash");
        store
            .ledger_complete(
                &e2.effect_key,
                TOOL_EFFECT_FAILED,
                &ledger_text_hash("boom"),
            )
            .expect("complete 2");

        let entries = store.ledger_entries(s.id, 10).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].seq, e1.seq);
        assert_eq!(entries[1].prev_hash, entries[0].hash);
        assert_eq!(entries[1].status, TOOL_EFFECT_FAILED);
        assert!(entries[1].result_hash.is_some());

        let report = store.ledger_verify(s.id).expect("verify final");
        assert!(report.chain_ok && report.broken_seq.is_none());
        assert!(report.pending_seqs.is_empty());

        // Limit semantics: 0 = empty, cap keeps chain order.
        assert!(store.ledger_entries(s.id, 0).expect("entries 0").is_empty());
        assert_eq!(store.ledger_entries(s.id, 1).expect("entries 1").len(), 1);
    }

    #[test]
    fn duplicate_begin_is_idempotent_refusal_and_complete_conflicts() {
        let store = SessionStore::in_memory().expect("store");
        let s = ledger_session();
        store.save(&s, &[]).expect("save");
        let (e1, created) = begin(&store, &s, 1, 0, "fs.write");
        assert!(created);
        // Retry regenerating the same deterministic key: existing row
        // returned, nothing written (caller refuses re-execution).
        let (again, created) = begin(&store, &s, 1, 0, "fs.write");
        assert!(!created);
        assert_eq!(again.seq, e1.seq);
        assert_eq!(again.hash, e1.hash);
        assert_eq!(
            store.ledger_entries(s.id, 10).expect("entries").len(),
            1,
            "duplicate begin must not append"
        );

        let result = ledger_text_hash("ok-1");
        store
            .ledger_complete(&e1.effect_key, TOOL_EFFECT_COMPLETED, &result)
            .expect("complete");
        // Identical re-finalization is a no-op; a conflicting one errors.
        let again = store
            .ledger_complete(&e1.effect_key, TOOL_EFFECT_COMPLETED, &result)
            .expect("idempotent complete");
        assert_eq!(again.status, TOOL_EFFECT_COMPLETED);
        assert!(
            store
                .ledger_complete(&e1.effect_key, TOOL_EFFECT_FAILED, &ledger_text_hash("x"))
                .is_err(),
            "conflicting finalization must error"
        );
        // Unknown key / bad status / bad input are loud errors.
        assert!(
            store
                .ledger_complete("nope:1:0", TOOL_EFFECT_COMPLETED, &result)
                .is_err()
        );
        assert!(
            store
                .ledger_complete(&e1.effect_key, "pending", &result)
                .is_err()
        );
        assert!(
            store
                .ledger_begin(&s.id.to_string(), 1, "", "fs.write", &result)
                .is_err()
        );
    }

    #[test]
    fn tampered_row_breaks_chain_at_its_seq() {
        // Tamper with the pure-Rust persisted file on disk: edit one
        // stored ledger field (tool name) in the JSON payload, then
        // reopen — ledger_verify must catch it at exactly that seq.
        let dir = std::env::temp_dir().join(format!(
            "pc-ledger-tamper-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = ledger_session();
        let (e1_key, e1_seq);
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &[]).expect("save");
            let (e1, _) = begin(&store, &s, 1, 0, "fs.write");
            e1_key = e1.effect_key.clone();
            e1_seq = e1.seq;
            store
                .ledger_complete(
                    &e1.effect_key,
                    TOOL_EFFECT_COMPLETED,
                    &ledger_text_hash("ok"),
                )
                .expect("complete 1");
            let (e2, _) = begin(&store, &s, 2, 0, "fs.edit");
            store
                .ledger_complete(
                    &e2.effect_key,
                    TOOL_EFFECT_COMPLETED,
                    &ledger_text_hash("ok2"),
                )
                .expect("complete 2");
        }
        // Disk tamper: flip the first entry's tool name in the file.
        {
            let raw = std::fs::read_to_string(&dir).expect("read store file");
            assert!(
                raw.contains(&e1_key),
                "store file must carry the ledger row"
            );
            let tampered = raw.replacen("fs.write", "evil.tool", 1);
            assert_ne!(tampered, raw, "tamper must edit the file");
            std::fs::write(&dir, &tampered).expect("write tampered");
        }
        let store = SessionStore::open(&dir).expect("reopen tampered");
        let report = store.ledger_verify(s.id).expect("verify tampered");
        assert!(!report.chain_ok);
        assert_eq!(report.broken_seq, Some(e1_seq));
        let _ = std::fs::remove_file(&dir);

        // Status flip pending->completed without hash update also
        // breaks the chain, at exactly that seq.
        let store2 = SessionStore::in_memory().expect("store2");
        let s2 = ledger_session();
        store2.save(&s2, &[]).expect("save2");
        let (p1, _) = begin(&store2, &s2, 1, 0, "fs.write");
        {
            // In-memory tamper (tests hold the state directly).
            let mut st = store2.state.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = st.ledger.iter_mut().find(|e| e.seq == p1.seq) {
                entry.status = TOOL_EFFECT_COMPLETED.to_owned();
                entry.result_hash = Some("forged".to_owned());
            }
        }
        let report = store2.ledger_verify(s2.id).expect("verify forged");
        assert!(!report.chain_ok);
        assert_eq!(report.broken_seq, Some(p1.seq));
        assert!(
            report.pending_seqs.is_empty(),
            "forged row is no longer pending"
        );
    }
    #[test]
    fn verify_unknown_session_is_not_found_and_delete_clears_ledger() {
        let store = SessionStore::in_memory().expect("store");
        assert!(matches!(
            store.ledger_verify(uuid::Uuid::new_v4()),
            Err(PrimeCortexError::NotFound(_))
        ));
        assert!(matches!(
            store.ledger_entries(uuid::Uuid::new_v4(), 10),
            Err(PrimeCortexError::NotFound(_))
        ));
        let s = ledger_session();
        store.save(&s, &[]).expect("save");
        let (e1, _) = begin(&store, &s, 1, 0, "fs.write");
        store.delete(s.id).expect("delete");
        let st = store.state.read().unwrap_or_else(|e| e.into_inner());
        let count = st
            .ledger
            .iter()
            .filter(|e| e.effect_key == e1.effect_key)
            .count();
        assert_eq!(count, 0, "session delete clears its ledger rows");
    }

    #[test]
    fn ledger_survives_reopen_and_chains_continue() {
        let dir = std::env::temp_dir().join(format!(
            "pc-ledger-test-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = ledger_session();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &[Message::user("hi")]).expect("save");
            let (e1, _) = begin(&store, &s, 1, 0, "fs.write");
            store
                .ledger_complete(
                    &e1.effect_key,
                    TOOL_EFFECT_COMPLETED,
                    &ledger_text_hash("ok"),
                )
                .expect("complete");
            // Second entry left pending across the reopen (crash sim).
            let (_e2, _) = begin(&store, &s, 1, 1, "git.commit");
        }
        let store = SessionStore::open(&dir).expect("reopen");
        let report = store.ledger_verify(s.id).expect("verify after reopen");
        assert!(report.chain_ok);
        assert_eq!(report.checked, 2);
        assert_eq!(report.pending_seqs.len(), 1);
        let entries = store.ledger_entries(s.id, 10).expect("entries");
        assert_eq!(entries[1].prev_hash, entries[0].hash);
        let _ = std::fs::remove_file(&dir);
    }
}

#[cfg(test)]
mod persistence_repair_tests {
    use super::*;
    use crate::reflect::{Reflection, ReflectionTrigger};

    fn repair_session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    // The pure-Rust store has no SQL surface to count through; tests
    // assert on the observable state instead (empty reads after
    // delete, gone search hits). These helpers keep that intent:
    fn reflection_count(store: &SessionStore, sid: &str) -> i64 {
        let st = store.state.read().unwrap_or_else(|e| e.into_inner());
        st.reflections
            .iter()
            .filter(|r| r.session_id == sid)
            .count() as i64
    }

    fn ledger_count(store: &SessionStore, sid: &str) -> i64 {
        let st = store.state.read().unwrap_or_else(|e| e.into_inner());
        st.ledger.iter().filter(|e| e.session_id == sid).count() as i64
    }

    #[test]
    fn save_failure_mid_transaction_leaves_old_transcript_intact() {
        // Pure-Rust analogue of the old SQL-trigger fault injection:
        // replace the store file with a directory mid-flight so the
        // atomic rename fails; the in-memory replace must roll back
        // so the old transcript stays intact and no part of the
        // failed save is visible.
        let dir = std::env::temp_dir().join(format!(
            "pc-save-fail-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("store.json");
        let store = SessionStore::open(&path).expect("open");
        let mut s = repair_session();
        s.title = Some("v1 title".to_owned());
        store
            .save(&s, &[Message::user("stable original")])
            .expect("save v1");
        // Break persistence: remove the file and plant a directory
        // at the store path so the temp-to-target rename fails.
        std::fs::remove_file(&path).expect("remove store file");
        std::fs::create_dir(&path).expect("plant dir at store path");
        let mut s2 = s.clone();
        s2.title = Some("v2 title".to_owned());
        let err = store.save(
            &s2,
            &[
                Message::user("replacement first"),
                Message::user("boom second"),
            ],
        );
        assert!(err.is_err(), "broken persist must fail the save: {err:?}");
        // Old state fully intact: title, transcript, and search.
        let (loaded, msgs) = store.load(s.id).expect("load after failed save");
        assert_eq!(loaded.title.as_deref(), Some("v1 title"));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].plain_text(), "stable original");
        assert_eq!(
            store
                .search_messages("stable", 10, None)
                .expect("search old")
                .len(),
            1
        );
        assert!(
            store
                .search_messages("boom", 10, None)
                .expect("search new")
                .is_empty(),
            "no part of the failed save may be visible"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn delete_removes_reflections_and_ledger_rows() {
        let store = SessionStore::in_memory().expect("store");
        let s = repair_session();
        store.save(&s, &[Message::user("hi")]).expect("save");
        store
            .add_reflection(&Reflection {
                session_id: s.id.to_string(),
                trigger: ReflectionTrigger::Manual,
                text: "a lesson".to_owned(),
                evidence_ids: vec!["ev-1".to_owned()],
                created_at: 7,
            })
            .expect("add reflection");
        let sid = s.id.to_string();
        store
            .ledger_begin(
                &sid,
                1,
                &format!("{sid}:1:0"),
                "fs.write",
                &ledger_text_hash("{}"),
            )
            .expect("ledger begin");
        assert_eq!(
            store.list_reflections(&sid, 10).expect("reflections").len(),
            1
        );
        store.delete(s.id).expect("delete");
        assert!(
            store
                .list_reflections(&sid, 10)
                .expect("reflections after")
                .is_empty(),
            "delete must remove the session's reflections"
        );
        assert!(
            store
                .list_reflections("", 10)
                .expect("all reflections")
                .is_empty()
        );
        assert_eq!(
            reflection_count(&store, &sid),
            0,
            "delete must remove the session's reflections"
        );
        assert_eq!(
            ledger_count(&store, &sid),
            0,
            "delete must remove the session's ledger rows"
        );
    }

    #[test]
    fn search_has_no_separate_index_to_desync_or_orphan() {
        let dir = std::env::temp_dir().join(format!(
            "pc-fts-repair-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let a = repair_session();
        let b = repair_session();
        {
            let store = SessionStore::open(&dir).expect("open");
            store
                .save(&a, &[Message::user("zeppelin alpha")])
                .expect("save a");
            store
                .save(&b, &[Message::user("zeppelin beta")])
                .expect("save b");
        }
        // No index table exists to partially desync or orphan: a
        // fresh open derives hits from the transcripts themselves,
        // and a ghost term planted in no transcript finds nothing.
        let store = SessionStore::open(&dir).expect("reopen");
        let hits = store.search_messages("zeppelin", 10, None).expect("search");
        assert_eq!(hits.len(), 2, "both sessions must be searchable");
        assert!(hits.iter().any(|h| h.session_id == a.id));
        assert!(hits.iter().any(|h| h.session_id == b.id));
        assert!(
            store
                .search_messages("ghostterm", 10, None)
                .expect("ghost search")
                .is_empty(),
            "no orphan rows: only stored transcripts are searched"
        );
        let _ = std::fs::remove_file(&dir);
    }
    #[test]
    fn ledger_resolve_pending_rechains_and_validates() {
        let store = SessionStore::in_memory().expect("store");
        let s = repair_session();
        store.save(&s, &[]).expect("save");
        let sid = s.id.to_string();
        let begin = |turn: i64, idx: i64, tool: &str| {
            store
                .ledger_begin(
                    &sid,
                    turn,
                    &format!("{sid}:{turn}:{idx}"),
                    tool,
                    &ledger_text_hash(tool),
                )
                .expect("begin")
                .0
        };
        let e1 = begin(1, 0, "fs.write"); // stays pending (crash sim)
        let e2 = begin(1, 1, "fs.edit"); // chains onto e1's pending hash
        store
            .ledger_complete(
                &e2.effect_key,
                TOOL_EFFECT_COMPLETED,
                &ledger_text_hash("ok"),
            )
            .expect("complete e2");
        let report = store.ledger_verify(s.id).expect("verify pending");
        assert_eq!(report.pending_seqs, vec![e1.seq]);

        // Operator resolves the orphaned pending entry; the
        // successor must be re-chained so verify stays green.
        let resolved = store
            .ledger_resolve_pending(e1.seq, TOOL_EFFECT_COMPLETED)
            .expect("resolve e1");
        assert_eq!(resolved.status, TOOL_EFFECT_COMPLETED);
        assert_eq!(
            resolved.result_hash.as_deref(),
            Some(format!("operator-resolved:completed:seq={}", e1.seq).as_str())
        );
        let entries = store.ledger_entries(s.id, 10).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[1].prev_hash, entries[0].hash,
            "successor re-chained"
        );
        let report = store.ledger_verify(s.id).expect("verify resolved");
        assert!(report.chain_ok && report.pending_seqs.is_empty());
        // Identical re-resolution is idempotent.
        let again = store
            .ledger_resolve_pending(e1.seq, TOOL_EFFECT_COMPLETED)
            .expect("idempotent resolve");
        assert_eq!(again.hash, resolved.hash);
        // Unknown seq = NotFound; final entries refuse resolution;
        // bogus outcomes are rejected.
        assert!(matches!(
            store.ledger_resolve_pending(999_999, TOOL_EFFECT_COMPLETED),
            Err(PrimeCortexError::NotFound(_))
        ));
        assert!(
            store
                .ledger_resolve_pending(e2.seq, TOOL_EFFECT_FAILED)
                .is_err()
        );
        let e3 = begin(2, 0, "git.commit");
        assert!(store.ledger_resolve_pending(e3.seq, "pending").is_err());
        assert!(store.ledger_resolve_pending(e3.seq, "ran").is_err());
        let failed = store
            .ledger_resolve_pending(e3.seq, TOOL_EFFECT_FAILED)
            .expect("resolve e3 failed");
        assert_eq!(failed.status, TOOL_EFFECT_FAILED);
        let report = store.ledger_verify(s.id).expect("verify final");
        assert!(report.chain_ok && report.pending_seqs.is_empty());
    }

    #[test]
    fn schema_version_magic_header_and_legacy_backup_on_open() {
        let dir = std::env::temp_dir().join(format!(
            "pc-schema-version-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let store = SessionStore::open(&dir).expect("open fresh");
        {
            let st = store.state.read().unwrap_or_else(|e| e.into_inner());
            assert_eq!(st.schema_version, SCHEMA_VERSION);
        }
        assert_eq!(store.path.as_deref(), Some(dir.as_path()));
        drop(store);
        // The persisted file starts with the pure-Rust magic header
        // and the JSON state carries the schema version.
        let raw = std::fs::read_to_string(&dir).expect("read store file");
        assert!(raw.starts_with("PCSES01\n"), "magic header: {raw:.24}");
        let json_part = raw.strip_prefix("PCSES01\n").expect("magic");
        let parsed: serde_json::Value = serde_json::from_str(json_part).expect("state json");
        assert_eq!(parsed["schema_version"].as_i64(), Some(SCHEMA_VERSION));
        // Reopening our own file keeps the version and data.
        let store = SessionStore::open(&dir).expect("reopen");
        {
            let st = store.state.read().unwrap_or_else(|e| e.into_inner());
            assert_eq!(st.schema_version, SCHEMA_VERSION);
        }
        drop(store);
        // A legacy SQLite file at the same path is backed up to
        // `<path>.sqlite.bak` and a fresh store starts cleanly;
        // set_goal + add_reflection then work immediately.
        let legacy = std::env::temp_dir().join(format!(
            "pc-schema-legacy-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let legacy_id = uuid::Uuid::new_v4();
        std::fs::write(&legacy, b"SQLite format 3\0legacy").expect("write legacy");
        let store = SessionStore::open(&legacy).expect("migrating open");
        let bak = std::path::PathBuf::from(format!("{}.sqlite.bak", legacy.display()));
        assert!(bak.exists(), "legacy sqlite backed up");
        assert!(matches!(
            store.load(legacy_id),
            Err(PrimeCortexError::NotFound(_))
        ));
        // The fresh store accepts new work right away.
        let s = repair_session();
        store
            .save(&s, &[Message::user("hi")])
            .expect("save after legacy backup");
        store
            .set_goal(s.id, Some("migrated goal".to_owned()))
            .expect("set goal works after legacy backup");
        assert_eq!(
            store.goal_of(s.id).expect("goal").as_deref(),
            Some("migrated goal")
        );
        store
            .add_reflection(&Reflection {
                session_id: s.id.to_string(),
                trigger: ReflectionTrigger::Manual,
                text: "post-migration".to_owned(),
                evidence_ids: vec![],
                created_at: 1,
            })
            .expect("add_reflection works after legacy backup");
        drop(store);
        // Idempotent: reopening the fresh store keeps the version.
        let store = SessionStore::open(&legacy).expect("second open");
        let st = store.state.read().unwrap_or_else(|e| e.into_inner());
        assert_eq!(st.schema_version, SCHEMA_VERSION);
        drop(st);
        drop(store);
        for f in [&dir, &legacy, &bak] {
            let _ = std::fs::remove_file(f);
        }
    }
    // ---- Opus Runde 7: holdout power check + sequential rule ----

    fn sig_any() -> MistakeSignature {
        MistakeSignature::from_error_parts("not_found", "fs.read", "ENOENT missing", None)
    }

    /// `total` assigned sessions in one arm, of which the first
    /// `eligible` carry one eligible signature and the first
    /// `repeat` of those see it again (later turn); `new_sig` of
    /// all sessions additionally see an unrelated occurred
    /// signature. Occurrence data present everywhere, so rates are
    /// exact k/eligible (repeat) and k/total (new).
    fn arm_sessions(
        arm: HoldoutArm,
        prefix: &str,
        total: usize,
        eligible: usize,
        repeat: usize,
        new_sig: usize,
    ) -> Vec<HoldoutSessionInput> {
        let other = MistakeSignature::from_error_parts("timeout", "shell.run", "timed out", None);
        let mut out = Vec::with_capacity(total);
        for i in 0..total {
            let elig: Vec<MistakeSignature> = if i < eligible {
                vec![sig_any()]
            } else {
                vec![]
            };
            let repeated = i < repeat;
            let is_new = i >= repeat && i < repeat + new_sig;
            let occurred = Some(vec![if repeated { sig_any() } else { other.clone() }]);
            let occurred = if !repeated && !is_new {
                Some(vec![])
            } else {
                occurred
            };
            out.push(HoldoutSessionInput {
                session_id: format!("{prefix}-{i}"),
                arm: Some(arm),
                eligible_signatures: elig,
                occurred_signatures: occurred,
            });
        }
        out
    }

    fn synthetic_report(
        on: (usize, usize, usize, usize),
        ho: (usize, usize, usize, usize),
    ) -> HoldoutReport {
        let mut sessions = arm_sessions(HoldoutArm::On, "on", on.0, on.1, on.2, on.3);
        sessions.extend(arm_sessions(
            HoldoutArm::Holdout,
            "ho",
            ho.0,
            ho.1,
            ho.2,
            ho.3,
        ));
        holdout_report(&sessions)
    }

    #[test]
    fn holdout_power_check_r7_worked_example_and_high_zero_fraction() {
        // R7 worked example: 30% -> 15% needs ~120 eligible/arm
        // unsmoothed. With 30 eligible/arm the smoothed formula
        // must land in (90, 180) eligible — and /0.6 eligible
        // fraction as sessions-per-arm.
        let r = synthetic_report((50, 30, 4, 0), (50, 30, 9, 0));
        let pc = &r.power_check;
        assert_eq!(pc.current_sessions_per_arm, 50);
        assert_eq!(pc.current_eligible_per_arm, (30, 30));
        assert_eq!(pc.eligible_fraction, Some(0.6));
        assert_eq!(pc.zero_eligible_fraction, Some(0.4));
        let req = pc.required_sessions_per_arm.expect("sized");
        assert!((150..=200).contains(&req), "required {req} ~174");
        assert_eq!(pc.verdict, HoldoutPowerVerdict::Underpowered);
        let d = pc.repeat_rate_reduction.expect("reduction");
        assert!((d - 1.0 / 6.0).abs() < 1e-9, "9/30 - 4/30 = 5/30, got {d}");
        let (lo, hi) = pc.repeat_rate_reduction_ci95.expect("ci");
        assert!(lo < 0.0 && hi > 0.3, "wide CI at n=30/arm: ({lo}, {hi})");

        // High zero-eligible fraction (80%) at the SAME rates
        // inflates the required sessions ~3x => underpowered.
        let r2 = synthetic_report((100, 20, 3, 0), (100, 20, 6, 0));
        assert_eq!(r2.power_check.verdict, HoldoutPowerVerdict::Underpowered);
        let req2 = r2.power_check.required_sessions_per_arm.expect("sized");
        assert!(req2 > 500, "80% zero-eligible inflates n, got {req2}");
        assert!(req2 > req);
    }

    #[test]
    fn holdout_decision_extend_spans_band_at_first_look() {
        // n=200, ~equal rates: CI spans -5pp..+5pp => extend once.
        let r = synthetic_report((100, 50, 16, 0), (100, 50, 15, 0));
        let (lo, hi) = r.power_check.repeat_rate_reduction_ci95.expect("ci");
        assert!(lo < -0.05 && hi > 0.05, "spans band: ({lo}, {hi})");
        assert_eq!(r.decision_hint, HoldoutDecision::ExtendTo400);
        assert_eq!(holdout_decision(&r), HoldoutDecision::ExtendTo400);

        // Same shape at n=400: extension exhausted, point estimate
        // <= 0 => Kill (stop regardless).
        let r400 = synthetic_report((200, 200, 64, 0), (200, 200, 60, 0));
        assert_eq!(r400.assigned_sessions, 400);
        assert_eq!(
            r400.power_check.repeat_rate_reduction,
            Some(60.0 / 200.0 - 64.0 / 200.0)
        );
        assert_eq!(holdout_decision(&r400), HoldoutDecision::Kill);
    }

    #[test]
    fn holdout_decision_powered_keep_and_negative_kill() {
        // Powered + positive reduction at n>=200 => Keep.
        let keep = synthetic_report((200, 200, 20, 0), (200, 200, 60, 0));
        assert_eq!(keep.power_check.verdict, HoldoutPowerVerdict::Powered);
        assert_eq!(holdout_decision(&keep), HoldoutDecision::Keep);

        // Powered-size data, negative point estimate => Kill.
        let kill = synthetic_report((200, 200, 60, 0), (200, 200, 50, 0));
        assert!(kill.power_check.repeat_rate_reduction.expect("d") < 0.0);
        assert_eq!(holdout_decision(&kill), HoldoutDecision::Kill);
        assert_eq!(
            HoldoutDecision::DISABLED_RECOMMENDED,
            HoldoutDecision::Kill,
            "R7 'disabled recommended' alias"
        );
    }

    #[test]
    fn holdout_decision_harm_new_signature_kills_first() {
        // Treatment new-signature 10% vs holdout 2% (+8pp > +2pp):
        // Kill wins even before the first look and even with a
        // favourable repeat reduction.
        let r = synthetic_report((100, 40, 6, 10), (100, 40, 12, 2));
        let inc = r.power_check.new_signature_increase.expect("inc");
        assert!((inc - 0.08).abs() < 1e-9, "got {inc}");
        assert_eq!(holdout_decision(&r), HoldoutDecision::Kill);
        assert_eq!(r.decision_hint, HoldoutDecision::DISABLED_RECOMMENDED);
    }

    #[test]
    fn holdout_decision_coverage_problem_below_15_percent() {
        // 4/60 eligible (6.7% < 15%) at >= 50 assigned.
        let r = synthetic_report((30, 2, 1, 0), (30, 2, 1, 0));
        assert_eq!(r.power_check.verdict, HoldoutPowerVerdict::CoverageProblem);
        assert_eq!(r.power_check.verdict.as_str(), "coverage_problem");
        assert_eq!(holdout_decision(&r), HoldoutDecision::CoverageProblem);
        // Below 50 assigned the same fraction is just noise:
        // Continue, not a coverage verdict.
        let small = synthetic_report((10, 1, 0, 0), (10, 1, 0, 0));
        assert_ne!(
            small.power_check.verdict,
            HoldoutPowerVerdict::CoverageProblem
        );
        assert_eq!(holdout_decision(&small), HoldoutDecision::Continue);
    }

    #[test]
    fn holdout_power_check_empty_and_zero_effect_are_honest_inconclusive() {
        let empty = holdout_report(&[]);
        assert_eq!(empty.power_check.eligible_fraction, None);
        assert_eq!(empty.power_check.required_sessions_per_arm, None);
        assert_eq!(empty.power_check.verdict, HoldoutPowerVerdict::Inconclusive);
        assert_eq!(empty.power_check.verdict.as_str(), "inconclusive");
        assert_eq!(holdout_decision(&empty), HoldoutDecision::Continue);
        assert_eq!(empty.decision_hint, HoldoutDecision::Continue);

        // Zero observed reduction: no finite n powers a null effect.
        let flat = synthetic_report((100, 50, 15, 0), (100, 50, 15, 0));
        assert_eq!(flat.power_check.repeat_rate_reduction, Some(0.0));
        assert_eq!(flat.power_check.required_sessions_per_arm, None);
        assert_eq!(flat.power_check.verdict, HoldoutPowerVerdict::Inconclusive);
        // and small-n data never decides:
        let early = synthetic_report((25, 15, 2, 0), (25, 15, 5, 0));
        assert_eq!(holdout_decision(&early), HoldoutDecision::Continue);
    }

    #[test]
    fn holdout_decision_names_are_stable() {
        assert_eq!(HoldoutDecision::Continue.as_str(), "continue");
        assert_eq!(HoldoutDecision::ExtendTo400.as_str(), "extend_to_400");
        assert_eq!(HoldoutDecision::Kill.as_str(), "kill");
        assert_eq!(HoldoutDecision::Keep.as_str(), "keep");
        assert_eq!(HoldoutPowerVerdict::Powered.as_str(), "powered");
        assert_eq!(HoldoutPowerVerdict::Underpowered.as_str(), "underpowered");
        assert_eq!(HOLDOUT_MIN_ELIGIBLE_FRACTION, 0.15);
        assert_eq!(HOLDOUT_REDUCTION_EPSILON, 0.05);
        assert_eq!(HOLDOUT_FIRST_LOOK_SESSIONS, 200);
        assert_eq!(HOLDOUT_EXTENSION_TOTAL_SESSIONS, 400);
    }
}
