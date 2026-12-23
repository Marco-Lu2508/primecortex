//! Per-connection fetch policy for the CDP reader (rows B4, B9):
//! the store verdict applied to every paused request, so redirects
//! and click-away navigations are enforced too — not only the
//! navigation a tool asked for. In private agent sessions an `Ask`
//! page waits for the person's answer; the person's
//! own browser (user profile / panel) only hard-blocks `Block`
//! hosts, because a human driving that tab must never be stopped
//! by an agent permission prompt.
//!
//! The state sits behind one `Arc` so a refresh (store installed
//! after launch, full-access flipped between turns) reaches the
//! reader task without re-attaching the tab.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct PolicyInner {
    store: Mutex<Option<crate::builtins::browser_data::BrowserDataStore>>,
    full_access: AtomicBool,
    agent_private: bool,
    session_id: String,
    downloads: Arc<Mutex<Vec<serde_json::Value>>>,
}

/// Shared fetch-policy state for one CDP connection (clone = share).
#[derive(Clone)]
pub(crate) struct FetchPolicy {
    inner: Arc<PolicyInner>,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            inner: Arc::new(PolicyInner {
                store: Mutex::new(None),
                full_access: AtomicBool::new(false),
                agent_private: true,
                session_id: String::new(),
                downloads: Arc::new(Mutex::new(Vec::new())),
            }),
        }
    }
}

impl FetchPolicy {
    /// Policy for a freshly launched/taken-over session.
    pub(crate) fn for_session(owner: &str, agent_private: bool) -> Self {
        Self {
            inner: Arc::new(PolicyInner {
                store: Mutex::new(crate::builtins::browser_data::shared_browser_store()),
                full_access: AtomicBool::new(false),
                agent_private,
                session_id: owner.to_owned(),
                downloads: Arc::new(Mutex::new(Vec::new())),
            }),
        }
    }

    /// An agent session of `owner` with its own `store`.
    #[cfg(test)]
    pub(crate) fn with_store(
        owner: &str,
        store: crate::builtins::browser_data::BrowserDataStore,
    ) -> Self {
        let policy = Self::for_session(owner, true);
        *policy.inner.store.lock().expect("store") = Some(store);
        policy
    }

    /// Shared store handle (the reader's snapshot source).
    pub(crate) fn store(&self) -> Option<crate::builtins::browser_data::BrowserDataStore> {
        self.inner.store.lock().ok().and_then(|g| g.clone())
    }

    /// Whether this is a private agent session (full verdicts).
    pub(crate) fn agent_private(&self) -> bool {
        self.inner.agent_private
    }

    /// Owning chat session id for prompts.
    pub(crate) fn session_id(&self) -> &str {
        &self.inner.session_id
    }

    /// Current full-access flag.
    pub(crate) fn full_access(&self) -> bool {
        self.inner.full_access.load(Ordering::Acquire)
    }

    /// Refresh from the live shared store / this turn's access mode.
    /// Called on owned-session access so a turn that switched full
    /// access on (or a store installed after launch) applies to the
    /// already-attached reader immediately.
    pub(crate) fn refresh(&self, full_access: bool) {
        self.inner.full_access.store(full_access, Ordering::Release);
        let shared = crate::builtins::browser_data::shared_browser_store();
        if shared.is_some()
            && let Ok(mut slot) = self.inner.store.lock()
            && slot.is_none()
        {
            *slot = shared;
        }
    }

    /// Downloads begun on this connection (reader + tools share it).
    pub(crate) fn downloads_list(&self) -> Arc<Mutex<Vec<serde_json::Value>>> {
        Arc::clone(&self.inner.downloads)
    }

    /// Verdict for one main-document URL.
    pub(crate) fn document_verdict(&self, url: &str) -> crate::builtins::browser_data::Verdict {
        use crate::builtins::browser_data::Verdict;
        let Some(store) = self.store() else {
            return Verdict::Allow;
        };
        let host = crate::builtins::browser_data::host_of(url);
        if host.is_empty() {
            return Verdict::Allow;
        }
        let verdict = store.browse_verdict(&host, self.full_access());
        if self.agent_private() {
            verdict
        } else if verdict == Verdict::Block {
            Verdict::Block
        } else {
            Verdict::Allow
        }
    }
}
