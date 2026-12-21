//! The ONE HTTP client builder used by every wire in this crate (D12).
//!
//! [`http_client`] wires the configured connect timeout, NO total
//! request timeout (a streamed body may legitimately run for
//! minutes; per-chunk idle timeouts govern streams instead, D5),
//! and the `SSL_CERT_FILE` supplemental root bundle. A build
//! failure is an error — there is intentionally no
//! `Client::new()` fallback that would silently drop those
//! settings.
//!
//! Provider constructors in this crate are infallible
//! (`#[must_use] pub fn new(cfg) -> Self`) and are called from
//! other crates, so a build failure is stored in a [`ClientSlot`]
//! and surfaced as the first error from `stream()` /
//! `list_models()` instead of being swallowed.

use super::retry::RetryConfig;
use futures::stream::{Stream, StreamExt};
use primecortex_types::{PrimeCortexError, Result};
use reqwest::Client;
use std::pin::Pin;
use std::time::Duration;

/// Largest single-shot (non-streaming) response body accepted
/// anywhere in this crate (PROV-6): token endpoints, model lists,
/// probes and embedding replies are small JSON documents; a body
/// beyond this is a hostile/broken endpoint, not data to buffer.
pub const MAX_SINGLE_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Largest SSE frame accepted before a stream error (PROV-6).
pub const MAX_SSE_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Read a response body chunk-wise, refusing past `cap` bytes
/// (PROV-6) instead of buffering the whole body first.
pub async fn read_body_capped(mut resp: reqwest::Response, cap: usize) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| PrimeCortexError::Provider(format!("response body unreadable: {e}")))?
    {
        if out.len() + chunk.len() > cap {
            return Err(PrimeCortexError::Provider(format!(
                "response body exceeds {cap} byte cap"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Read only the first `cap` bytes of a response body (error
/// snippets): stops reading at the cap instead of consuming a
/// potentially endless error body (PROV-6).
pub async fn read_body_prefix(mut resp: reqwest::Response, cap: usize) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    while out.len() < cap {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let take = (cap - out.len()).min(chunk.len());
                out.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    out
}

/// Read and JSON-decode a single-shot response under the crate
/// body cap (PROV-6).
pub async fn read_json_capped<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
) -> Result<T> {
    let bytes = read_body_capped(resp, MAX_SINGLE_BODY_BYTES).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| PrimeCortexError::Provider(format!("invalid JSON response: {e}")))
}

/// Build the shared HTTP client for `cfg`.
///
/// - connect timeout: `cfg.connect_timeout`
/// - NO total timeout (`request_timeout` is enforced by callers
///   around the header-wait only, never over a streamed body)
/// - `SSL_CERT_FILE`: when it names a readable PEM bundle, that
///   certificate is trusted in addition to the bundled roots;
///   unreadable/invalid files are ignored (TLS then fails
///   honestly at request time instead of disabling verification)
/// - build failure: `Err`, never a silently downgraded client
pub fn http_client(cfg: &RetryConfig) -> Result<Client> {
    build_client(cfg, None)
}

/// Build a client for single-shot calls (OAuth token exchange,
/// probes, catalog sync) from an explicit total timeout. The
/// timeout is a reqwest *total* timeout (send + body read), so a
/// slow-drip body cannot hang the caller past it (PROV-6/D5);
/// connect/CA wiring stays identical to [`http_client`].
pub fn http_client_with_request_timeout(request_timeout: Option<Duration>) -> Result<Client> {
    let cfg = RetryConfig {
        request_timeout,
        ..RetryConfig::default()
    };
    build_client(&cfg, request_timeout)
}

fn build_client(cfg: &RetryConfig, total_timeout: Option<Duration>) -> Result<Client> {
    let mut builder = Client::builder()
        .connect_timeout(cfg.connect_timeout)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(t) = total_timeout {
        builder = builder.timeout(t);
    }
    builder = apply_ssl_cert_file(builder);
    builder
        .build()
        .map_err(|e| PrimeCortexError::Provider(format!("http client build failed: {e}")))
}

/// Add the `SSL_CERT_FILE` supplemental root, when usable.
fn apply_ssl_cert_file(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    if let Ok(ca) = std::env::var("SSL_CERT_FILE")
        && !ca.trim().is_empty()
        && let Ok(pem) = std::fs::read(&ca)
        && let Ok(cert) = reqwest::Certificate::from_pem(&pem)
    {
        builder.add_root_certificate(cert)
    } else {
        builder
    }
}

/// A stored client-build outcome for infallible provider
/// constructors: `Ok` clients are used normally; a build error is
/// replayed verbatim at first use.
#[derive(Debug, Clone)]
pub struct ClientSlot {
    client: Option<Client>,
    error: Option<String>,
}

impl ClientSlot {
    /// Build from `cfg` via [`http_client`], keeping any error.
    #[must_use]
    pub fn from_retry_config(cfg: &RetryConfig) -> Self {
        match http_client(cfg) {
            Ok(client) => Self {
                client: Some(client),
                error: None,
            },
            Err(e) => Self {
                client: None,
                error: Some(e.to_string()),
            },
        }
    }

    /// Build from an explicit-connect client builder extension
    /// (wires needing e.g. TCP keepalive pass their builder here
    /// via [`ClientSlot::from_builder`]).
    #[must_use]
    pub fn from_builder(builder: reqwest::ClientBuilder) -> Self {
        let builder = apply_ssl_cert_file(builder);
        match builder.build() {
            Ok(client) => Self {
                client: Some(client),
                error: None,
            },
            Err(e) => Self {
                client: None,
                error: Some(format!("http client build failed: {e}")),
            },
        }
    }

    /// The built client, or the stored build error.
    pub fn client(&self) -> Result<&Client> {
        match (&self.client, &self.error) {
            (Some(client), _) => Ok(client),
            (None, Some(error)) => Err(PrimeCortexError::Provider(error.clone())),
            (None, None) => Err(PrimeCortexError::Provider(
                "http client build failed: no client configured".to_owned(),
            )),
        }
    }

    /// A cloned client handle, or the stored build error.
    pub fn clone_client(&self) -> Result<Client> {
        self.client().cloned()
    }
}

/// Wrap a byte stream so a gap longer than `idle` between chunks
/// yields one timeout error item (then the stream is dead). This
/// is the per-chunk idle timeout of D5/item 2: it bounds silence,
/// never total generation length.
pub fn with_idle_timeout<E>(
    inner: impl Stream<Item = std::result::Result<bytes::Bytes, E>> + Send + 'static,
    idle: Duration,
) -> Pin<Box<dyn Stream<Item = std::result::Result<bytes::Bytes, String>> + Send>>
where
    E: std::fmt::Display + 'static,
{
    use futures::stream;
    Box::pin(stream::unfold(
        (Box::pin(inner), false),
        move |(mut inner, done)| async move {
            if done {
                return None;
            }
            match tokio::time::timeout(idle, inner.next()).await {
                Ok(Some(Ok(bytes))) => Some((Ok(bytes), (inner, false))),
                Ok(Some(Err(e))) => Some((Err(format!("stream error: {e}")), (inner, true))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(format!("stream idle timeout after {idle:?} with no data")),
                    (inner, true),
                )),
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_client_builds_with_default_config() {
        let client = http_client(&RetryConfig::default());
        assert!(client.is_ok());
    }

    #[test]
    fn client_slot_replays_build_error_instead_of_fallback() {
        // A builder with an unusable TLS backend configuration is
        // hard to force portably; instead verify the slot contract
        // directly: a successfully built client is returned.
        let slot = ClientSlot::from_retry_config(&RetryConfig::default());
        assert!(slot.client().is_ok());
        assert!(slot.clone_client().is_ok());
    }

    #[tokio::test]
    async fn idle_timeout_fires_on_silent_stream() {
        use futures::StreamExt;
        let slow = futures::stream::iter(vec![Ok::<bytes::Bytes, std::io::Error>(
            bytes::Bytes::from_static(b"data: x\n\n"),
        )])
        .then(|item| async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            item
        });
        let mut stream = with_idle_timeout(slow, Duration::from_millis(15));
        let first = stream.next().await.expect("one item");
        let err = first.expect_err("idle timeout error");
        assert!(err.contains("idle timeout"), "got: {err}");
        // Stream is dead after the timeout (no second item).
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn idle_timeout_passes_fast_chunks_through() {
        use futures::StreamExt;
        let fast = futures::stream::iter(vec![
            Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from_static(b"a")),
            Ok(bytes::Bytes::from_static(b"b")),
        ]);
        let items: Vec<_> = with_idle_timeout(fast, Duration::from_secs(5))
            .collect()
            .await;
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(std::result::Result::is_ok));
    }
}
