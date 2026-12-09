//! The Think-Act-Observe agent loop.
//!
//! One turn = stream the model, collect text + tool calls, execute tools
//! (approval-gated), feed results back, repeat until the model stops or the
//! step budget runs out. Compaction and memory injection hook in here.

pub mod agent;
pub mod compaction;
pub mod guardrails;
pub mod session_store;
pub mod sink;

pub use agent::{
    Agent, AgentConfig, Approver, AsyncApprover, SharedAsyncApprover, SharedTurnObserver,
    TurnObserver, TurnOutcome,
};
pub use compaction::compact;
pub use guardrails::{GuardrailDecision, Guardrails};
pub use session_store::SessionStore;
pub use sink::{SessionSink, StoreSink};
