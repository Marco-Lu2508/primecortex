//! Shared domain types for PrimeCortex.
//!
//! Everything that crosses a crate boundary lives here behind small,
//! serde-friendly structs: sessions, messages, tool calls, memory entries
//! and skills. This crate has no I/O and no async — it is the contract.

pub mod error;
pub mod memory;
pub mod message;
pub mod session;
pub mod skill;
pub mod text;
pub mod text_utf8;
pub mod tool;

pub use error::{PrimeCortexError, Result};
pub use memory::{MemoryEntry, MemoryKind};
pub use message::{ContentPart, Message, Role};
pub use session::{Session, SessionId, SessionState};
pub use skill::{Skill, SkillStatus};
pub use text::truncate_preview;
pub use tool::{ToolCall, ToolDefinition, ToolOutput};
