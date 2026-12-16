//! Repeated-open digest cache (per session, bounded): when the
//! model opens the same URL again while still on that page and
//! the visible text is unchanged (hash revalidation on every
//! hit), the cached bounded digest is returned with a short note
//! instead of a full reload. The cache is cleared by mutating
//! navigation side effects (click / fill / submit through
//! `browser.run`, any `browser.cua` call) so a post-action page
//! is never served stale. At most [`DIGEST_CACHE_MAX`] entries;
//! the oldest-stored entry is evicted first.
use super::wait_change::fetch_visible_text;
use super::*;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Max cached digests per browser session.
pub(crate) const DIGEST_CACHE_MAX: usize = 8;

/// One cached digest plus the visible-text hash it was stored
/// under (revalidation key).
#[derive(Debug, Clone)]
pub(crate) struct CachedDigest {
    pub(crate) digest: serde_json::Value,
    pub(crate) text_hash: u64,
    pub(crate) stored_ms: u64,
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

impl BrowserSession {
    /// Drop every cached digest (mutating side-effect boundary).
    pub(crate) fn clear_digest_cache(&mut self) {
        self.digest_cache.clear();
    }

    /// Store `digest` for `url` under the hash of the page's
    /// current visible text, evicting the oldest entry at the cap.
    pub(crate) async fn store_digest_cache(&mut self, url: &str, digest: serde_json::Value) {
        if url.is_empty() {
            return;
        }
        let text = fetch_visible_text(self, None).await;
        let entry = CachedDigest {
            digest,
            text_hash: hash_text(&text),
            stored_ms: now_ms(),
        };
        if !self.digest_cache.contains_key(url) && self.digest_cache.len() >= DIGEST_CACHE_MAX {
            let oldest = self
                .digest_cache
                .iter()
                .min_by_key(|(_, e)| e.stored_ms)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.digest_cache.remove(&k);
            }
        }
        self.digest_cache.insert(url.to_owned(), entry);
    }

    /// Cached digest for `url` when the session is still on that
    /// URL and the visible text hash still matches. A hit costs
    /// one text read and no navigation/reload.
    pub(crate) async fn cached_digest_for(&mut self, url: &str) -> Option<serde_json::Value> {
        let entry = self.digest_cache.get(url)?.clone();
        let current_url = eval_string(self, "location.href").await.unwrap_or_default();
        if current_url != url {
            return None;
        }
        let text = fetch_visible_text(self, None).await;
        if hash_text(&text) == entry.text_hash {
            Some(entry.digest)
        } else {
            None
        }
    }
}

/// Short note attached to a cache-hit open reply.
pub(crate) const DIGEST_CACHE_NOTE: &str = "cached digest: same URL re-opened, page text unchanged (hash revalidated); no reload performed";
