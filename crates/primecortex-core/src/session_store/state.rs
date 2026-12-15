//! Stored row types and pure helpers for the session store.
//!
//! Runtime rows live in CortexDB tables (see `super::migrate`);
//! legacy `PCSES01` document shapes live in `super::migrate::legacy`.

use primecortex_types::{Role, Session, SessionId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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
pub(crate) fn ledger_entry_hash(entry: &LedgerEntry) -> String {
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
pub(crate) struct StoredReflection {
    /// Autoincrement id (insertion order; newest-id tiebreak).
    pub(crate) id: i64,
    /// Owning session id (string form).
    pub(crate) session_id: String,
    /// Trigger label (`to_json`/`from_json` pair in `reflect`).
    pub(crate) trigger: String,
    /// Full trigger context JSON.
    pub(crate) trigger_json: String,
    /// Verbal reflection text.
    pub(crate) text: String,
    /// Evidence ids (memory entry ids / message refs).
    pub(crate) evidence_ids: Vec<String>,
    /// Unix seconds of creation.
    pub(crate) created_at: i64,
}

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

/// Autoincrement counters row (`counters` table, key `"next"`).
/// Updated inside the same transaction as the rows it numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Counters {
    /// Next reflection id.
    #[serde(default = "one_i64")]
    pub(crate) next_reflection_id: i64,
    /// Next turn-injection seq.
    #[serde(default = "one_i64")]
    pub(crate) next_injection_seq: i64,
    /// Next ledger seq.
    #[serde(default = "one_i64")]
    pub(crate) next_ledger_seq: i64,
    /// Highest allocated effect-ledger turn index per session
    /// (CORE-16): monotonic per session independent of transcript
    /// shape, so in-turn compaction (which shrinks the persisted
    /// user-message count) can never renumber a later turn onto an
    /// earlier turn's effect keys.
    #[serde(default)]
    pub(crate) turn_index_by_session: std::collections::HashMap<String, i64>,
}

fn one_i64() -> i64 {
    1
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            next_reflection_id: 1,
            next_injection_seq: 1,
            next_ledger_seq: 1,
            turn_index_by_session: std::collections::HashMap::new(),
        }
    }
}

/// One persisted session row without its transcript (the
/// `session_meta` table value).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredSessionMeta {
    /// Session row (id/title/state/provider/model/cwd/timestamps/goal).
    pub(crate) session: Session,
    /// Parent link set by `fork` (`None` for roots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_id: Option<SessionId>,
    /// Persisted holdout arm label (`on`/`holdout`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) holdout_arm: Option<String>,
}

/// Verify one session's ledger slice (chain order): linkage +
/// hash recomputation + pending collection. Shared by
/// `ledger_verify` and migration verification.
pub(crate) fn verify_ledger_chain(entries: &[LedgerEntry]) -> LedgerVerifyReport {
    let mut report = LedgerVerifyReport {
        chain_ok: true,
        checked: entries.len(),
        broken_seq: None,
        pending_seqs: Vec::new(),
    };
    let mut expected_prev = LEDGER_GENESIS_HASH.to_owned();
    for entry in entries {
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
    report
}
