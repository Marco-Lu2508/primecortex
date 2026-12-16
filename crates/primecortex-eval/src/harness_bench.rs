//! Neutral cross-harness bench (T18): task bank, shared result
//! schema, offline PrimeCortex runner, report rendering and the
//! guarded live mode with its spend ledger. Bank v3 + the
//! learning-effect track + the shared fixture server landed in
//! T30 (`routes`, `learning`, `serve_task_fixtures`).
//!
//! The Hermes arm is *not* executed anywhere in this module — it
//! exists only as the shared [`BenchRow`] schema plus the manual
//! procedure in `docs/BENCHMARK-HERMES-ARM.md`. Default mode is
//! fully offline; live runs go through [`guard::resolve_mode`],
//! which prints a cost estimate and refuses without the explicit
//! acknowledgement flag and a within-cap projection.

pub mod bank;
pub mod bank_check;
pub mod bank_validate;
pub mod guard;
pub mod learning;
pub(crate) mod learning_count;
pub mod routes;
pub mod runaway_note;
pub mod runner;
pub mod schema;
pub mod score;
pub mod scoring;
pub mod server;
pub mod server_http;
pub mod support;

pub use bank::{HarnessBank, HarnessTask, PristineDir, TaskKind, load_bank};
pub use guard::{
    BenchMode, EST_TOKENS_PER_TASK, SpendSummary, append_spend_rows, budget_cap_usd,
    effective_prices, estimate_cost_for_tokens, estimate_cost_usd, estimate_tokens,
    format_estimate, model_price_per_1m, read_spend_file, resolve_mode, summarise_spend,
};
pub use learning::{
    LearningArm, learning_families, note_field, render_learning_summary, run_bank_learning,
};
pub use routes::{FixtureDelay, FixtureRoute, RoutesToml, confirmation_code};
pub use runner::{
    ApprovalPolicy, COMMAND_CHECK_TIMEOUT_SECS, RunBankOpts, chromium_configured, run_bank,
};
pub use schema::{
    BenchRow, SCHEMA_VERSION, format_tools_note, git_sha_and_source, pilot_record_to_row,
};
pub use score::render_report;
pub use scoring::{ScoreReport, ScoredCheck, format_score_human, map_tool_names, score_workspace};
pub use server::{FixtureServer, serve_task_fixtures};
