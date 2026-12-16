//! Agent Client Protocol (ACP) driver for Dirigent.
//!
//! Dirigent drives external agents over ACP; PrimeCortex exposes itself the
//! same way so it appears as a first-class agent row in the Dirigent
//! workbench with its own surface (transcript, tools, approvals) inside it.
//!
//! Phase 1 hardening: `session/cancel`, permission round-trips
//! ([`PermissionHandler`], deny-by-default), spec error codes
//! (`-32601`/`-32602`/`-32603`), and [`AcpEvent`] emission including
//! `ApprovalRequested`.

pub mod events;
pub mod fs;
pub mod permissions;
pub mod server;
pub mod transport;

pub use events::AcpEvent;
pub use fs::{
    FsAnswer, HostDelegatingReadTool, HostDelegatingWriteTool, HostFsBridge, SharedHostFs,
    confine_host_path, normalize_lexical, registry_with_host_fs,
};
pub use permissions::{
    AllowAllPermissions, DenyAllPermissions, PermissionHandler, PermissionRequest,
    SharedPermissionHandler,
};
pub use server::{
    AcpServer, DEFAULT_PERMISSION_TIMEOUT, EventSink, INTERNAL_ERROR, INVALID_PARAMS,
    INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, SESSION_NOT_FOUND, WireWriter,
};
pub use transport::{
    DEFAULT_MAX_CONCURRENT_REQUESTS, DEFAULT_MAX_LINE_BYTES, DEFAULT_OUTBOUND_CAPACITY,
    TransportLimits, serve_stdio, serve_stdio_over, serve_stdio_with_limits,
};
#[cfg(test)]
#[path = "utf8_smoke_tests.rs"]
mod utf8_smoke_tests;
