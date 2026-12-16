//! Session persistence on CortexDB: sessions, transcripts, wire-id
//! index, reflections, per-turn injection log and the tool-effect
//! ledger.
//!
//! Storage layout (one `Db` at `<legacy path>.cdb/`): `session_meta`
//! (key = session id, value = session row without transcript),
//! `messages` (key = `(session_id, seq)`, FTS over searchable text),
//! `wire_sessions` (wire id -> session id), `reflections`,
//! `turn_injections`, `ledger` (secondary indexes on `session_id`
//! and `effect_key`) and `counters`. `save` is one transaction;
//! ledger operations are single-key read-modify-write in one
//! transaction. Legacy `PCSES01` documents migrate resumably on
//! open (see [`migrate`]).
//!
//! Durability choice: the session database opens with
//! `Durability::Full` (transcripts are the audit trail); memory and
//! schedule stores use `Durability::Normal`. Timings are for the
//! benchmark task to measure, not claimed here.
//!
//! `delete` cascades meta, messages, injections, reflections and
//! the wire mapping in one transaction; ledger rows are retained
//! for audit (a later `ledger_verify` needs the session row again).
//! Retention decision (E5): retained by default across session
//! delete; `purge_ledger` (CLI: `sessions purge <id>
//! --with-ledger`) removes them explicitly and deliberately.

pub mod api;
pub mod audit;
pub mod crud;
pub mod holdout;
pub mod injections;
pub mod ledger;
pub mod ledger_ops;
pub mod legacy;
pub mod media_policy;
pub mod migrate;
pub mod migrate_verify;
pub mod power;
pub mod reflections;
pub mod report;
pub mod search;
pub mod state;

pub use api::SessionStore;
pub use holdout::{
    HOLDOUT_COVERAGE_MIN_ASSIGNED_SESSIONS, HOLDOUT_EXTENSION_TOTAL_SESSIONS,
    HOLDOUT_FIRST_LOOK_SESSIONS, HOLDOUT_MIN_ELIGIBLE_FRACTION,
    HOLDOUT_NEW_SIGNATURE_HARM_THRESHOLD, HOLDOUT_POWER_ALPHA, HOLDOUT_POWER_TARGET,
    HOLDOUT_REDUCTION_EPSILON, HoldoutArm, HoldoutArmMetrics, HoldoutDecision, HoldoutPowerCheck,
    HoldoutPowerVerdict, HoldoutSessionInput, MistakeSignature,
};
pub use media_policy::{MediaPolicy, strip_media_for_storage};
pub use power::{holdout_decision, holdout_power_check};
pub use reflections::MAX_REFLECTIONS_PER_SESSION;
pub use report::{HoldoutReport, holdout_report};
pub use state::{
    ActionAuditRow, INJECTION_PROVENANCE_HEURISTIC, INJECTION_PROVENANCE_MODEL,
    INJECTION_PROVENANCE_STORE, INJECTION_PROVENANCE_STORE_SHADOW, LEDGER_GENESIS_HASH,
    LedgerEntry, LedgerVerifyReport, SCHEMA_VERSION, SessionHit, TOOL_EFFECT_COMPLETED,
    TOOL_EFFECT_FAILED, TOOL_EFFECT_PENDING, TurnInjection, ledger_text_hash,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod delta_tests;
