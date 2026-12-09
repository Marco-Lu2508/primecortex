//! Offline evals and benchmarks.
//!
//! PrimeCortex's claim — faster and better than Hermes, Prime, Claude Code,
//! Codex and pi — is only true when measured. This crate runs deterministic
//! scenarios against the fake provider (no network, no keys) and scores
//! loop correctness, tool use and guardrail behaviour. Skill promotion in
//! `primecortex-skills` consumes these scores.

pub mod bench;
pub mod scenario;

pub use bench::{BenchReport, ScenarioScore, run_scenarios};
pub use scenario::Scenario;
