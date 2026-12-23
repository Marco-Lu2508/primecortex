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
    /// The user's own tab on their own computer: they may open their
    /// router or home server there; the agent is refused such pages when
    /// it wants to read them ([`super::guard_page`]).
    own_browser: AtomicBool,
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
                own_browser: AtomicBool::new(false),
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
                own_browser: AtomicBool::new(false),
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

    /// See [`PolicyInner::own_browser`].
    pub(crate) fn mark_own_browser(&self) {
        self.inner.own_browser.store(true, Ordering::Release);
    }

    pub(crate) fn is_own_browser(&self) -> bool {
        self.inner.own_browser.load(Ordering::Acquire)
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

    /// The site a download comes from, and whether it may start. Files
    /// a page makes itself (`blob:`) count for that page.
    pub(crate) fn download_verdict(
        &self,
        url: &str,
        page: &str,
    ) -> (String, crate::builtins::browser_data::Verdict) {
        use crate::builtins::browser_data::{Verdict, host_of};
        let host = Some(host_of(url))
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| host_of(page));
        let Some(store) = self.store() else {
            return (host, Verdict::Allow);
        };
        let verdict = crate::builtins::browser_perm::verdict_now(
            &store,
            self.session_id(),
            "download",
            &host,
            self.full_access(),
        );
        // In the person's own browser nobody asks them about their clicks.
        if verdict == Verdict::Ask && !self.agent_private() {
            return (host, Verdict::Allow);
        }
        (host, verdict)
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
