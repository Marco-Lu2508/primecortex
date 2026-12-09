//! The Think-Act-Observe agent loop.
//!
//! One turn = stream the model, collect text + tool calls, execute tools
//! (approval-gated), feed results back, repeat until the model stops or the
//! step budget runs out. Compaction and memory injection hook in here.

pub mod agent;
pub mod compaction;
pub mod guardrails;

pub use agent::{Agent, AgentConfig, TurnOutcome};
pub use compaction::compact;
pub use guardrails::{GuardrailDecision, Guardrails};
