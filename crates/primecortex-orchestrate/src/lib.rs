//! Subagent delegation and parallel waves.
//!
//! A wave runs independent child goals concurrently (each on its own
//! provider/agent instance) and collects structured outcomes. Scheduling
//! (cron-like triggers) layers on top in later waves.

pub mod wave;

pub use wave::{ChildOutcome, ChildTask, run_wave};
