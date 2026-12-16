//! Shared Vertex OAuth token cache (D17).
//!
//! The cache used to live per [`VertexProvider`] instance, while
//! catalog/routing build a fresh provider per resolve — so every
//! resolve stampeded the token endpoint again. This cache is
//! process-shared and keyed by a *credential fingerprint*
//! (SHA-256 of the canonical credential material + token URI;
//! the raw secret is never a key and never stored here): same
//! credentials fetch once across instances (per-fingerprint fetch
//! lock, held across the fetch with a cache re-check), different
//! credentials never share an entry.
//!
//! Test isolation: tests inject an isolated cache via
//! `VertexProvider::with_seams_and_token_cache`, or use unique
//! credential material per test against the shared default.

use crate::vertex::{CachedToken, VertexAuth};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;

/// SHA-256 hex fingerprint of one credential set. Including the
/// token URI keeps identical secrets aimed at different endpoints
/// in different entries; hashing keeps raw secrets out of keys,
/// logs and debug output.
#[must_use]
pub fn credential_fingerprint(auth: &VertexAuth) -> String {
    let material = match auth {
        VertexAuth::ServiceAccount(sa) => format!(
            "sa\0{}\0{}\0{}\0{}",
            sa.client_email,
            sa.token_uri.as_deref().unwrap_or(""),
            sa.private_key_id.as_deref().unwrap_or(""),
            sa.private_key,
        ),
        VertexAuth::AuthorizedUser(au) => format!(
            "au\0{}\0{}\0{}\0{}",
            au.client_id,
            au.token_uri.as_deref().unwrap_or(""),
            au.client_secret,
            au.refresh_token,
        ),
        VertexAuth::StaticBearer(token) => format!("static\0{token}"),
        VertexAuth::Broken(msg) => format!("broken\0{msg}"),
    };
    let digest = Sha256::digest(material.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Process-shared token cache keyed by credential fingerprint.
#[derive(Debug, Default)]
pub struct VertexTokenCache {
    entries: Arc<Mutex<BTreeMap<String, CachedToken>>>,
    fetch_locks: Arc<Mutex<BTreeMap<String, Arc<Mutex<()>>>>>,
}

static SHARED_CACHE: OnceLock<Arc<VertexTokenCache>> = OnceLock::new();

impl VertexTokenCache {
    /// A fresh, isolated cache (tests; production uses
    /// [`Self::shared`]).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The process-wide shared cache every default-constructed
    /// `VertexProvider` uses.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Arc::clone(SHARED_CACHE.get_or_init(|| Arc::new(VertexTokenCache::new())))
    }

    /// Cached token for `fingerprint` when still valid beyond the
    /// 60s refresh margin at `now_unix`; expired entries are
    /// dropped on sight.
    pub async fn cached(&self, fingerprint: &str, now_unix: u64) -> Option<String> {
        let mut entries = self.entries.lock().await;
        let valid = entries
            .get(fingerprint)
            .is_some_and(|c| now_unix + 60 < c.expires_at_unix);
        if valid {
            entries.get(fingerprint).map(|c| c.access_token.clone())
        } else {
            entries.remove(fingerprint);
            None
        }
    }

    /// Store a freshly fetched token under `fingerprint`.
    pub(crate) async fn store(&self, fingerprint: &str, token: CachedToken) {
        self.entries
            .lock()
            .await
            .insert(fingerprint.to_owned(), token);
    }

    /// Drop the entry for `fingerprint` (after a 401).
    pub async fn invalidate(&self, fingerprint: &str) {
        self.entries.lock().await.remove(fingerprint);
    }

    /// The per-fingerprint fetch lock: callers hold its guard
    /// across the token fetch and re-check [`Self::cached`]
    /// after acquiring it, so concurrent instances with the same
    /// credentials queue on one fetch instead of stampeding.
    pub async fn fetch_lock(&self, fingerprint: &str) -> Arc<Mutex<()>> {
        let mut locks = self.fetch_locks.lock().await;
        Arc::clone(
            locks
                .entry(fingerprint.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Test hygiene: drop one fingerprint's entry from any cache
    /// (including the shared default).
    pub async fn clear_for_test(&self, fingerprint: &str) {
        self.invalidate(fingerprint).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::{ClockJitter, TokioSleeper};
    use crate::vertex::{VertexAuth, VertexAuthorizedUser, VertexConfig, VertexProvider};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    /// Fake Google token endpoint: counts hits, answers
    /// `{"access_token":"tok-<hit>","expires_in":3600}`.
    async fn serve_token_endpoint(hits: Arc<StdMutex<u32>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&hits);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 8192];
                    let _ = sock.read(&mut buf).await;
                    let hit = {
                        let mut n = hits.lock().expect("lock");
                        *n += 1;
                        *n
                    };
                    let body = format!("{{\"access_token\":\"tok-{hit}\",\"expires_in\":3600}}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/token")
    }

    fn provider(token_uri: String, refresh: &str, cache: Arc<VertexTokenCache>) -> VertexProvider {
        VertexProvider::with_seams_and_token_cache(
            VertexConfig {
                project_id: "test-project".to_owned(),
                location: "global".to_owned(),
                model: "gemini-test".to_owned(),
                wire: crate::vertex::VertexWire::Gemini,
                auth: VertexAuth::AuthorizedUser(VertexAuthorizedUser {
                    client_id: "test-client".to_owned(),
                    client_secret: "test-secret".to_owned(),
                    refresh_token: refresh.to_owned(),
                    quota_project_id: None,
                    token_uri: Some(token_uri),
                }),
                api_version: "v1beta1".to_owned(),
                endpoint_override: None,
                labels: BTreeMap::new(),
                retry: crate::retry::RetryConfig {
                    request_timeout: Some(Duration::from_secs(5)),
                    ..crate::retry::RetryConfig::default()
                },
            },
            Arc::new(TokioSleeper),
            Arc::new(ClockJitter),
            cache,
        )
    }

    #[tokio::test]
    async fn same_credentials_fetch_once_across_instances() {
        // D17 red/green: two provider instances, same credentials,
        // one shared cache → one endpoint fetch (old per-instance
        // cache fetched twice).
        let hits = Arc::new(StdMutex::new(0));
        let uri = serve_token_endpoint(Arc::clone(&hits)).await;
        let cache = Arc::new(VertexTokenCache::new());
        let a = provider(uri.clone(), "refresh-shared", Arc::clone(&cache));
        let b = provider(uri, "refresh-shared", Arc::clone(&cache));
        let (ta, tb) = tokio::join!(a.bearer_token(), b.bearer_token());
        assert_eq!(ta.expect("a token"), tb.expect("b token"));
        assert_eq!(*hits.lock().expect("lock"), 1, "one shared fetch");
    }

    #[tokio::test]
    async fn different_credentials_never_share() {
        let hits = Arc::new(StdMutex::new(0));
        let uri = serve_token_endpoint(Arc::clone(&hits)).await;
        let cache = Arc::new(VertexTokenCache::new());
        let a = provider(uri.clone(), "refresh-a", Arc::clone(&cache));
        let b = provider(uri, "refresh-b", Arc::clone(&cache));
        let ta = a.bearer_token().await.expect("a token");
        let tb = b.bearer_token().await.expect("b token");
        assert_ne!(ta, tb, "distinct credentials, distinct tokens");
        assert_eq!(
            *hits.lock().expect("lock"),
            2,
            "one fetch per credential set"
        );
    }

    #[tokio::test]
    async fn default_providers_share_the_process_cache() {
        // Production wiring: VertexProvider::new (no injected
        // cache) shares across instances; unique refresh material
        // keeps this test isolated from the shared singleton.
        let hits = Arc::new(StdMutex::new(0));
        let uri = serve_token_endpoint(Arc::clone(&hits)).await;
        let unique = {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("refresh-default-{}-{nanos}", std::process::id())
        };
        let mk = |uri: String| {
            VertexProvider::new(VertexConfig {
                project_id: "test-project".to_owned(),
                location: "global".to_owned(),
                model: "gemini-test".to_owned(),
                wire: crate::vertex::VertexWire::Gemini,
                auth: VertexAuth::AuthorizedUser(VertexAuthorizedUser {
                    client_id: "test-client".to_owned(),
                    client_secret: "test-secret".to_owned(),
                    refresh_token: unique.clone(),
                    quota_project_id: None,
                    token_uri: Some(uri),
                }),
                api_version: "v1beta1".to_owned(),
                endpoint_override: None,
                labels: BTreeMap::new(),
                retry: crate::retry::RetryConfig {
                    request_timeout: Some(Duration::from_secs(5)),
                    ..crate::retry::RetryConfig::default()
                },
            })
        };
        let a = mk(uri.clone());
        let b = mk(uri);
        let ta = a.bearer_token().await.expect("a token");
        let tb = b.bearer_token().await.expect("b token");
        assert_eq!(ta, tb);
        assert_eq!(
            *hits.lock().expect("lock"),
            1,
            "shared default cache fetched once"
        );
        // Leave the singleton clean for other tests.
        a.invalidate_cached_token().await;
        let _ = b;
    }

    #[test]
    fn fingerprint_differs_by_credential_and_hides_secrets() {
        let mk = |refresh: &str| {
            VertexAuth::AuthorizedUser(VertexAuthorizedUser {
                client_id: "cid".to_owned(),
                client_secret: "shh-secret".to_owned(),
                refresh_token: refresh.to_owned(),
                quota_project_id: None,
                token_uri: None,
            })
        };
        let fa = credential_fingerprint(&mk("refresh-a"));
        let fb = credential_fingerprint(&mk("refresh-b"));
        assert_ne!(fa, fb);
        assert_eq!(fa, credential_fingerprint(&mk("refresh-a")));
        assert!(!fa.contains("shh-secret") && !fa.contains("refresh-a"));
        assert_eq!(fa.len(), 64);
    }
}
