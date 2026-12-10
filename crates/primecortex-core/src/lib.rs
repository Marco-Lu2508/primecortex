//! The Think-Act-Observe agent loop.
//!
//! One turn = stream the model, collect text + tool calls, execute tools
//! (approval-gated), feed results back, repeat until the model stops or the
//! step budget runs out. Compaction and memory injection hook in here.

pub mod agent;
pub mod compaction;
pub mod guardrails;
pub mod hooks;
pub mod redact;
pub mod session_store;
pub mod sink;

pub use agent::{
    Agent, AgentConfig, Approver, AsyncApprover, MAX_SELF_REFINE_ROUNDS, SharedAsyncApprover,
    SharedTurnObserver, TurnObserver, TurnOutcome, self_refine_continues,
};
pub use compaction::{
    CompactionConfig, CompactionMode, CompactionOutcome, Compactor, compact,
    estimate_message_tokens, estimate_tokens,
};
pub use guardrails::{GuardrailDecision, Guardrails};
pub use hooks::{HookNotifier, HookPipeline, HookVerdict, NoopHooks};
pub use redact::{REDACTED, RedactingHook, redact_str, redact_value};
pub use session_store::SessionStore;
pub use sink::{SessionSink, StoreSink};
