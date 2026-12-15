//! Proactive Always-On Agent (opt-in — default OFF = 0 solo cost).
//!
//! Users define **Standing Responsibilities**. The research loop
//! (Phase A) is mechanically read-only via [`guard`] and meters
//! tokens before it runs; findings become deduplicated
//! **Action-Cards** with sources and a run id. A card's draft runs
//! only after explicit approval in a normal session (Phase B).
//!
//! Host requirement: the ticker lives in the web process (started
//! from `serve()` when a persistent store is attached and proactive
//! mode is enabled; the config API can start/stop it later).
//! There is no ticker in the
//! daemon or `schedule run` processes in this task — proactive
//! requires the web process, like `schedule run` requires its
//! foreground process. Deferred: CortexDB storage for proactive
//! state, webhook-route wiring for event checks, morning digest,
//! salience learning beyond hit counters, plain-text card parser
//! fallback, daemon ticker hosts, multi-user responsibilities.

pub mod cards;
pub mod config;
pub mod gateway;
pub mod guard;
pub mod loop_engine;
pub mod run;
pub mod state;
pub mod store;
pub mod triggers;

pub use config::{ProactiveState, compute_state_hash, current_utc_day};
pub use gateway::deliver_card_to_gateways;
pub use guard::{build_proactive_readonly_registry, is_proactive_read_only_tool};
pub use loop_engine::{
    AUTO_PAUSE_NO_ACCEPT_RUNS, AUTO_PAUSE_REASON, CHECK_TIMEOUT_ENV, DEEP_RESERVE_TOKENS,
    DEFAULT_CHECK_TIMEOUT_SECS, ProactiveRunRequest, ProactiveRunner, ProactiveRunnerOutcome,
    SCAN_RESERVE_TOKENS, check_timeout, parse_check_timeout_secs, run_responsibility_check,
};
pub use run::{ProactiveRunOutcome, ProactiveRunRecord, ProactiveRunTrigger};
pub use state::{
    ActionCard, ActionCardStatus, CardSource, IgnoredPatternKind, IgnoredPatternRow,
    MAX_EXCERPT_CHARS, PROACTIVE_FILE_NAME, ProactiveGatewayTarget, ProactivePriority,
    StandingResponsibility, sanitize_excerpt,
};
pub use store::ProactiveStore;

#[cfg(test)]
mod loop_tests;
#[cfg(test)]
mod tests;
