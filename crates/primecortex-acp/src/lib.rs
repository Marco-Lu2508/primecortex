//! Agent Client Protocol (ACP) driver for Dirigent.
//!
//! Dirigent drives external agents over ACP; PrimeCortex exposes itself the
//! same way so it appears as a first-class agent row in the Dirigent
//! workbench with its own surface (transcript, tools, approvals) inside it.

pub mod events;
pub mod server;

pub use events::AcpEvent;
pub use server::AcpServer;
