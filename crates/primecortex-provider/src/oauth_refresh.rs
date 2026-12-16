//! Store-aware OAuth refresh (D16): reload-before-refresh plus
//! compare-and-swap save inside the callers' CAS loop.
//!
//! The previous loop loaded the token once, ran the network
//! refresh, then CAS-saved. With a rotating refresh token that
//! loses races at the *provider*: two processes refresh the same
//! `R1` concurrently, the first rotates it to `R2`, and the
//! second's `R1` presentation fails `invalid_grant` — even though
//! the winner's fresh token is sitting in the shared store.
//!
//! This loop instead reloads the store at the top of every round
//! (so a refresh always presents the newest on-disk refresh
//! token), CAS-saves successes against the access token it read,
//! and on a refresh *error* reloads before deciding: if another
//! refresher rotated the stored token meanwhile, the loop returns
//! the winner's token (or refreshes again with the rotated
//! refresh token when it is still expired) instead of surfacing
//! the loser's `invalid_grant`. A genuinely revoked token errors
//! after the bounded rounds with the last provider error.

use crate::oauth::{OAuthProviderProfile, OAuthTokenStore, StoredOAuthToken};
use primecortex_types::{PrimeCortexError, Result};
use std::path::Path;

/// Refresh the stored token for `provider_id` and persist it with
/// compare-and-swap (D16): reload-before-refresh each round, CAS
/// save on success, reload-and-retry on refresh errors caused by
/// a concurrent rotation. A still-valid stored token is returned
/// without any network call.
pub async fn refresh_oauth_token_and_store(
    profile: &OAuthProviderProfile,
    provider_id: &str,
    data_dir: &Path,
) -> Result<StoredOAuthToken> {
    const ROUNDS: usize = 4;
    let mut last_err: Option<PrimeCortexError> = None;
    for round in 0..ROUNDS {
        // Reload-before-refresh: never present a refresh token
        // read before another process may have rotated it.
        let mut store = OAuthTokenStore::load(data_dir)?;
        let existing = store.get(provider_id).cloned().ok_or_else(|| {
            PrimeCortexError::Provider(format!(
                "no OAuth token saved for {provider_id}; run login first"
            ))
        })?;
        if !existing.is_expired() {
            return Ok(existing);
        }
        let expected_access = existing.access_token.clone();
        match crate::oauth::refresh_oauth_token(profile, &existing).await {
            Ok(updated) => {
                if store.cas_upsert(
                    provider_id,
                    Some(&expected_access),
                    updated.clone(),
                    data_dir,
                )? {
                    return Ok(updated);
                }
                // Lost the CAS race: loop reloads the winner.
            }
            Err(err) => {
                last_err = Some(err);
                if round + 1 < ROUNDS {
                    // Give a concurrent winner a moment to CAS-save,
                    // then loop: the reload at the top returns its
                    // token when valid, or refreshes with the
                    // rotated refresh token when still expired. An
                    // unchanged store simply retries the refresh
                    // (bounded by ROUNDS) before the error surfaces.
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }
        }
    }
    if let Some(err) = last_err {
        return Err(err);
    }
    let store = OAuthTokenStore::load(data_dir)?;
    store.get(provider_id).cloned().ok_or_else(|| {
        PrimeCortexError::Provider(format!(
            "no OAuth token saved for {provider_id}; run login first"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::find_oauth_profile;
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("pc-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn tok(access: &str, refresh: &str, expires_at: i64) -> StoredOAuthToken {
        StoredOAuthToken {
            access_token: access.to_owned(),
            refresh_token: Some(refresh.to_owned()),
            token_type: "Bearer".to_owned(),
            expires_at_unix: Some(expires_at),
            account_hint: None,
            token_url: None,
            client_id: Some("test-client".to_owned()),
        }
    }

    /// Rotating-refresh fake token endpoint with a 2-arrival
    /// barrier: the first arrival presenting the current refresh
    /// token rotates it and succeeds; the second arrival (same
    /// old token) gets `invalid_grant`. Returns `(url, state)`
    /// where state is `(current_refresh, issued_access_count)`.
    async fn serve_rotating_endpoint() -> (String, Arc<Mutex<(String, u32)>>) {
        let state = Arc::new(Mutex::new(("R1".to_owned(), 1u32)));
        let arrived = Arc::new(Mutex::new(0u32));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let returned_state = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&state);
                let arrived = Arc::clone(&arrived);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let body = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let presented = body
                        .split('&')
                        .find_map(|kv| kv.strip_prefix("refresh_token="))
                        .unwrap_or("")
                        .to_owned();
                    let order = {
                        let mut a = arrived.lock().expect("lock");
                        *a += 1;
                        *a
                    };
                    // Barrier: hold the first arrival until the
                    // second (or a timeout) so both racers present
                    // R1 before either outcome is decided.
                    for _ in 0..40 {
                        if *arrived.lock().expect("lock") >= 2 {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    let (status, payload) = {
                        let mut st = state.lock().expect("lock");
                        if presented == st.0 && order == 1 {
                            st.1 += 1;
                            let access = format!("A{}", st.1);
                            st.0 = format!("R{}", st.1);
                            let refresh = st.0.clone();
                            (
                                200,
                                format!(
                                    "{{\"access_token\":\"{access}\",\"refresh_token\":\"{refresh}\",\"expires_in\":3600,\"token_type\":\"Bearer\"}}"
                                ),
                            )
                        } else {
                            (400, "{\"error\":\"invalid_grant\"}".to_owned())
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}/token"), returned_state)
    }

    #[tokio::test]
    async fn concurrent_rotating_refreshers_both_succeed() {
        // D16 red/green: two concurrent refreshers, one rotating
        // endpoint. Old behaviour: the loser surfaces
        // `invalid_grant`. Fixed: both return the winner's token
        // and the rotated refresh token survives on disk.
        let dir = unique_dir("oauth-refresh-race");
        let (url, state) = serve_rotating_endpoint().await;
        let mut seed = OAuthTokenStore::default();
        let mut seeded = tok("A1", "R1", 1);
        seeded.token_url = Some(url);
        seed.upsert("openai", seeded, &dir).expect("seed");
        let profile = find_oauth_profile("openai").expect("profile");
        let (r1, r2) = tokio::join!(
            refresh_oauth_token_and_store(profile, "openai", &dir),
            refresh_oauth_token_and_store(profile, "openai", &dir),
        );
        let t1 = r1.expect("first refresher succeeds");
        let t2 = r2.expect("second refresher succeeds");
        assert_eq!(t1.access_token, "A2", "both see the rotated access token");
        assert_eq!(t2.access_token, "A2");
        assert_eq!(t1.refresh_token.as_deref(), Some("R2"));
        let stored = OAuthTokenStore::load(&dir).expect("reload");
        let stored = stored.get("openai").expect("stored token");
        assert_eq!(stored.access_token, "A2");
        assert_eq!(
            stored.refresh_token.as_deref(),
            Some("R2"),
            "rotated refresh token not lost"
        );
        let (current, issued) = state.lock().expect("lock").clone();
        assert_eq!((current.as_str(), issued), ("R2", 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_save_never_clobbers_rotated_or_foreign_tokens() {
        // D16 (save side): a stale in-memory snapshot saved after
        // another process rotated tokens must not clobber them,
        // and entries added elsewhere survive the merge.
        let dir = unique_dir("oauth-save-merge");
        let mut store_a = OAuthTokenStore::default();
        store_a
            .upsert("openai", tok("A1", "R1", 1), &dir)
            .expect("seed openai");
        store_a
            .upsert("anthropic", tok("X1", "RX1", 1), &dir)
            .expect("seed anthropic");
        // Process A loads its (soon stale) snapshot.
        let stale = OAuthTokenStore::load(&dir).expect("load stale");
        // Process B rotates both tokens and adds a third provider.
        let far_future = 4_102_444_800;
        let mut store_b = OAuthTokenStore::load(&dir).expect("load b");
        store_b
            .upsert("openai", tok("A2", "R2", far_future), &dir)
            .expect("rotate openai");
        store_b
            .upsert("anthropic", tok("X2", "RX2", far_future), &dir)
            .expect("rotate anthropic");
        store_b
            .upsert("google", tok("G1", "RG1", far_future), &dir)
            .expect("add google");
        // A saves its stale snapshot (expired entries).
        stale.save(&dir).expect("stale save");
        let reloaded = OAuthTokenStore::load(&dir).expect("reload");
        assert_eq!(
            reloaded.get("openai").expect("openai").access_token,
            "A2",
            "rotated access token must survive a stale save"
        );
        assert_eq!(
            reloaded
                .get("openai")
                .expect("openai")
                .refresh_token
                .as_deref(),
            Some("R2"),
            "rotated refresh token must survive a stale save"
        );
        assert_eq!(
            reloaded.get("anthropic").expect("anthropic").access_token,
            "X2"
        );
        assert_eq!(
            reloaded.get("google").expect("google").access_token,
            "G1",
            "foreign entry added after the snapshot must survive"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
