//! Permission round-trips between agent and host (Dirigent).
//!
//! Blueprint §1 (Security row) + §2.12: gated tools ask the host via
//! `session/request_permission` before running. This trait is the host
//! side of that round-trip expressed in-process for Phase 1: the server
//! emits/handles an [`ApprovalRequested`](crate::AcpEvent::ApprovalRequested)
//! event and awaits the host's `bool` answer. The default
//! implementation ([`DenyAllPermissions`]) refuses everything —
//! deny-by-default is the security posture from `ARCHITECTURE.md`
//! ("deny-by-default when no approver is attached"), never allow.
//!
//! The trait is async because the real Dirigent round-trip waits on a
//! UI answer over stdio; tests use the fakes in this module.

use async_trait::async_trait;
use std::sync::Arc;

/// One permission question.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionRequest {
    /// Session awaiting approval.
    pub session_id: String,
    /// Tool name seeking approval.
    pub tool: String,
    /// JSON arguments the tool would run with.
    pub arguments: serde_json::Value,
}

/// Host-side permission handler.
///
/// Implementors answer `true` to allow exactly this one call
/// (`allow_once` semantics). Session/always persistence is a host/US
/// concern layered above this trait, not baked into the answer.
#[async_trait]
pub trait PermissionHandler: Send + Sync {
    /// Decide whether `request` may run; `true` allows this one call.
    async fn request_permission(&self, request: &PermissionRequest) -> bool;
}

/// Deny-by-default handler: every gated tool is refused.
///
/// Use unless a host (Dirigent UI, CLI prompt, test fake) is attached.
#[derive(Debug, Default)]
pub struct DenyAllPermissions;

#[async_trait]
impl PermissionHandler for DenyAllPermissions {
    async fn request_permission(&self, _request: &PermissionRequest) -> bool {
        false
    }
}

/// Always-allow handler — tests and fully trusted local runs only.
///
/// Reaching for this in production defeats the guardrail layer; prefer a
/// handler that inspects the request (or [`DenyAllPermissions`]).
#[derive(Debug, Default)]
pub struct AllowAllPermissions;

#[async_trait]
impl PermissionHandler for AllowAllPermissions {
    async fn request_permission(&self, _request: &PermissionRequest) -> bool {
        true
    }
}

/// Shared handler handle.
pub type SharedPermissionHandler = Arc<dyn PermissionHandler>;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Records requests and answers with a fixed verdict.
    pub struct RecordingPermissions {
        pub allow: bool,
        pub seen: std::sync::Mutex<Vec<PermissionRequest>>,
    }

    impl RecordingPermissions {
        /// A recorder answering `allow` for every request.
        #[must_use]
        pub fn new(allow: bool) -> Self {
            Self {
                allow,
                seen: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl PermissionHandler for RecordingPermissions {
        async fn request_permission(&self, request: &PermissionRequest) -> bool {
            match self.seen.lock() {
                Ok(mut guard) => guard.push(request.clone()),
                Err(poisoned) => poisoned.into_inner().push(request.clone()),
            }
            self.allow
        }
    }

    #[tokio::test]
    async fn deny_all_refuses_and_allow_all_grants() {
        let req = PermissionRequest {
            session_id: "s1".to_owned(),
            tool: "shell.run".to_owned(),
            arguments: serde_json::json!({"command": "ls"}),
        };
        assert!(!DenyAllPermissions.request_permission(&req).await);
        assert!(AllowAllPermissions.request_permission(&req).await);
    }
}
