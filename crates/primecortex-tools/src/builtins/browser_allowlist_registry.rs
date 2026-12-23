//! Per-session registration for [`PrivateOriginAllowlist`]s.
//!
//! The bench runner (and any in-process caller driving parallel
//! runs) registers the allowlist for its tool-session id instead
//! of mutating process-global env; browser session launches
//! resolve registration first, then the
//! `PRIMECORTEX_BROWSER_ALLOW_ORIGINS` env var, then empty.

use crate::builtins::browser_allowlist::PrivateOriginAllowlist;
use primecortex_types::Result;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

fn registry() -> &'static Mutex<HashMap<String, Arc<PrivateOriginAllowlist>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<PrivateOriginAllowlist>>>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register the private-origin allowlist for one tool session id
/// (explicit in-process API). Browser sessions launched for that
/// session id — including the shared live browser a tool call
/// inherits from it — resolve this list ahead of the env var.
/// Registration is keyed by session id, so parallel runs with
/// distinct ids never share state; call
/// [`clear_browser_private_allowlist`] when the run ends.
pub fn set_browser_private_allowlist(session_id: &str, allowlist: Arc<PrivateOriginAllowlist>) {
    let mut map = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert(session_id.to_owned(), allowlist);
}

/// Drop the registration made by [`set_browser_private_allowlist`].
pub fn clear_browser_private_allowlist(session_id: &str) {
    let mut map = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.remove(session_id);
}

/// The registered allowlist for `session_id`, if any.
#[must_use]
pub fn browser_private_allowlist_for(session_id: &str) -> Option<Arc<PrivateOriginAllowlist>> {
    let map = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.get(session_id).cloned()
}

/// Resolve the allowlist for a browser session/tool context:
/// the first registration matching any of `session_ids` (in
/// order), else [`PrivateOriginAllowlist::from_env`].
pub(crate) fn resolve_browser_allowlist(
    session_ids: &[&str],
) -> Result<Arc<PrivateOriginAllowlist>> {
    for id in session_ids {
        if let Some(found) = browser_private_allowlist_for(id) {
            return Ok(Arc::new(found.for_chat(Some(id))));
        }
    }
    let chat = session_ids.first().copied();
    Ok(Arc::new(PrivateOriginAllowlist::from_env()?.for_chat(chat)))
}
