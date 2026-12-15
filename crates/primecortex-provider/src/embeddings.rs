//! Embedding trait + deterministic fake + OpenAI-compatible client.
//!
//! Hybrid memory recall (see `primecortex-memory`) can mix a vector
//! similarity term into its ranking when an [`Embedder`] is configured;
//! without one it stays FTS/confidence/recency only. Implementors:
//!
//! - [`FakeEmbedder`]: deterministic bag-of-words vectors (tests/evals,
//!   offline). Similar texts (shared vocabulary) get high cosine
//!   similarity; disjoint texts get ~0. No hashing tricks, no network.
//! - [`OpenAiEmbedder`]: `POST {base}/embeddings` (OpenAI-compatible),
//!   behind this trait so the memory crate never depends on HTTP.
//!   Constructed from env by [`OpenAiEmbedder::from_env`] — never called
//!   in tests (a local stub may be used via a custom `base_url`).
//!
//! Cosine similarity lives here as a pure helper ([`cosine_similarity`])
//! so every caller ranks vectors the same way.

use crate::http_client::ClientSlot;
use crate::retry::RetryConfig;
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result};
use std::sync::Arc;

/// Total bound for one embeddings request (send + body), applied
/// around the call — the shared client itself has no total
/// timeout (D5/D12).
const EMBED_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Turns text into a fixed-dimension vector.
#[async_trait]
pub trait Embedder: Send + Sync {
    /// Stable embedder slug, e.g. `fake` or `openai-compatible`.
    fn slug(&self) -> &str;
    /// Embedding model id.
    fn model(&self) -> &str;
    /// Vector dimension produced by this embedder.
    fn dimension(&self) -> usize;
    /// Embed one text.
    async fn embed(&self, text: &str) -> Result<Vec<f32>>;
    /// Embed many texts (default: sequential [`Embedder::embed`]).
    async fn embed_many(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for text in texts {
            out.push(self.embed(text).await?);
        }
        Ok(out)
    }
}

/// Shared embedder handle.
pub type SharedEmbedder = Arc<dyn Embedder>;

/// Cosine similarity in `[-1, 1]`; `0.0` for empty, mismatched-dimension
/// or zero-norm inputs (never `NaN` — callers rank with it directly).
#[must_use]
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0f32;
    let mut norm_a = 0f32;
    let mut norm_b = 0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom <= f32::EPSILON {
        return 0.0;
    }
    (dot / denom).clamp(-1.0, 1.0)
}

/// Deterministic offline embedder: bag-of-words over the normalized
/// vocabulary with a fixed dimension. Each distinct token hashes (FNV-1a)
/// to one dimension bucket with a sign, and the vector is L2-normalized,
/// so texts sharing vocabulary land close together and disjoint texts
/// land near-orthogonal. Good enough to prove the vector path; it is
/// NOT a semantic model and must never be sold as one.
#[derive(Debug, Clone)]
pub struct FakeEmbedder {
    dimension: usize,
}

impl Default for FakeEmbedder {
    fn default() -> Self {
        Self::new(64)
    }
}

impl FakeEmbedder {
    /// A fake embedder with `dimension` buckets (clamped to >= 8).
    #[must_use]
    pub fn new(dimension: usize) -> Self {
        Self {
            dimension: dimension.max(8),
        }
    }
}

fn fnv1a(token: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in token.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

impl FakeEmbedder {
    fn embed_sync(&self, text: &str) -> Vec<f32> {
        let mut vec = vec![0f32; self.dimension];
        for token in text.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
            if token.is_empty() {
                continue;
            }
            let hash = fnv1a(token);
            let idx = (hash % self.dimension as u64) as usize;
            let sign = if hash & 0x8000_0000 != 0 { -1.0 } else { 1.0 };
            vec[idx] += sign;
        }
        let norm: f32 = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > f32::EPSILON {
            for v in &mut vec {
                *v /= norm;
            }
        }
        vec
    }
}

#[async_trait]
impl Embedder for FakeEmbedder {
    fn slug(&self) -> &'static str {
        "fake"
    }
    fn model(&self) -> &'static str {
        "fake-embedder"
    }
    fn dimension(&self) -> usize {
        self.dimension
    }
    async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        Ok(self.embed_sync(text))
    }
}

/// Config for the OpenAI-compatible embeddings endpoint.
#[derive(Clone)]
pub struct OpenAiEmbedderConfig {
    /// Base URL without trailing slash, e.g. `https://router.example/v1`.
    pub base_url: String,
    /// API key (from env; never logged).
    pub api_key: String,
    /// Embedding model id, e.g. `text-embedding-3-small`.
    pub model: String,
    /// Provider slug for telemetry.
    pub slug: String,
}

impl std::fmt::Debug for OpenAiEmbedderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiEmbedderConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &crate::redacted_debug(&self.api_key))
            .field("model", &self.model)
            .field("slug", &self.slug)
            .finish()
    }
}

impl Default for OpenAiEmbedderConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:11434/v1".to_owned(),
            api_key: String::new(),
            model: "text-embedding-3-small".to_owned(),
            slug: "openai-compatible".to_owned(),
        }
    }
}

/// OpenAI-compatible embeddings client (`POST {base}/embeddings`).
/// Live calls happen only when a caller explicitly builds this from
/// env and invokes it — tests never do (offline-first).
pub struct OpenAiEmbedder {
    cfg: OpenAiEmbedderConfig,
    client: ClientSlot,
}

impl OpenAiEmbedder {
    /// Build from config.
    #[must_use]
    pub fn new(cfg: OpenAiEmbedderConfig) -> Self {
        let client = ClientSlot::from_retry_config(&RetryConfig {
            request_timeout: Some(EMBED_REQUEST_TIMEOUT),
            ..RetryConfig::default()
        });
        Self { cfg, client }
    }

    /// Build from env: `PRIMECORTEX_EMBEDDING_MODEL` (default
    /// `text-embedding-3-small`), `PRIMECORTEX_BASE_URL`,
    /// `PRIMECORTEX_API_KEY`, `PRIMECORTEX_PROVIDER`. Returns `None`
    /// when embeddings are not configured (no key) so callers fall
    /// back to FTS-only recall — and when
    /// `PRIMECORTEX_EMBEDDER=fake` is set, returns the deterministic
    /// fake instead (offline tests/evals).
    #[must_use]
    pub fn from_env() -> Option<SharedEmbedder> {
        if std::env::var("PRIMECORTEX_EMBEDDER").ok().as_deref() == Some("fake") {
            return Some(Arc::new(FakeEmbedder::default()));
        }
        let key = std::env::var("PRIMECORTEX_API_KEY")
            .ok()
            .filter(|v| !v.is_empty())?;
        Some(Arc::new(Self::new(OpenAiEmbedderConfig {
            base_url: std::env::var("PRIMECORTEX_BASE_URL")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_owned()),
            api_key: key,
            model: std::env::var("PRIMECORTEX_EMBEDDING_MODEL")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "text-embedding-3-small".to_owned()),
            slug: std::env::var("PRIMECORTEX_PROVIDER")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "openai-compatible".to_owned()),
        })))
    }

    fn endpoint(&self) -> String {
        format!("{}/embeddings", self.cfg.base_url.trim_end_matches('/'))
    }
}

#[async_trait]
impl Embedder for OpenAiEmbedder {
    fn slug(&self) -> &str {
        &self.cfg.slug
    }
    fn model(&self) -> &str {
        &self.cfg.model
    }
    fn dimension(&self) -> usize {
        // Unknown until the first response; hybrid recall only compares
        // vectors pairwise, so 0 here means "provider-reported".
        0
    }
    async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let body = serde_json::json!({
            "model": self.cfg.model,
            "input": text,
        });
        let client = self.client.clone_client()?;
        let attempt = async {
            let mut req = client.post(self.endpoint()).json(&body);
            if !self.cfg.api_key.is_empty() {
                req = req.bearer_auth(&self.cfg.api_key);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| PrimeCortexError::ProviderDetailed {
                    status: None,
                    message: format!("embeddings request failed: {e}"),
                })?;
            let status = resp.status();
            // PROV-6: capped body read (attempt is timeout-wrapped).
            let body_bytes = crate::http_client::read_body_capped(
                resp,
                crate::http_client::MAX_SINGLE_BODY_BYTES,
            )
            .await
            .map_err(|e| PrimeCortexError::ProviderDetailed {
                status: Some(status.as_u16()),
                message: format!("embeddings response unreadable: {e}"),
            })?;
            let text_body = String::from_utf8_lossy(&body_bytes).into_owned();
            if !status.is_success() {
                return Err(PrimeCortexError::ProviderDetailed {
                    status: Some(status.as_u16()),
                    message: format!(
                        "embeddings endpoint returned {status}: {}",
                        text_body.chars().take(300).collect::<String>()
                    ),
                });
            }
            Ok::<String, PrimeCortexError>(text_body)
        };
        let text_body = match tokio::time::timeout(EMBED_REQUEST_TIMEOUT, attempt).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(PrimeCortexError::ProviderDetailed {
                    status: None,
                    message: format!(
                        "embeddings request timed out after {EMBED_REQUEST_TIMEOUT:?}"
                    ),
                });
            }
        };
        parse_embedding_response(&text_body)
    }
}

/// Parse an OpenAI-compatible embeddings response
/// (`{"data":[{"index":0,"embedding":[...]}]}`) sorted by `index`.
/// Pure function — unit-tested with fixture JSON, no network.
pub fn parse_embedding_response(body: &str) -> Result<Vec<f32>> {
    let doc: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| PrimeCortexError::Provider(format!("embeddings response: {e}")))?;
    let mut items: Vec<(usize, Vec<f32>)> = Vec::new();
    let data = doc
        .get("data")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            PrimeCortexError::Provider("embeddings response has no data array".to_owned())
        })?;
    for item in data {
        let index = item
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let embedding = item
            .get("embedding")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                PrimeCortexError::Provider("embeddings item has no embedding array".to_owned())
            })?;
        let mut vec = Vec::with_capacity(embedding.len());
        for v in embedding {
            let f = v.as_f64().ok_or_else(|| {
                PrimeCortexError::Provider("embedding component is not a number".to_owned())
            })?;
            vec.push(f as f32);
        }
        items.push((index, vec));
    }
    items.sort_by_key(|(index, _)| *index);
    let (_, first) = items.into_iter().next().ok_or_else(|| {
        PrimeCortexError::Provider("embeddings response contained no vectors".to_owned())
    })?;
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_handles_degenerate_inputs() {
        assert_eq!(cosine_similarity(&[], &[]), 0.0);
        assert_eq!(cosine_similarity(&[1.0, 0.0], &[1.0]), 0.0);
        assert_eq!(cosine_similarity(&[0.0, 0.0], &[1.0, 1.0]), 0.0);
        assert!((cosine_similarity(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!((cosine_similarity(&[1.0, 0.0], &[-1.0, 0.0]) + 1.0).abs() < 1e-6);
        assert!(cosine_similarity(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
    }

    #[tokio::test]
    async fn fake_embedder_is_deterministic_and_vocabulary_sensitive() {
        let emb = FakeEmbedder::default();
        assert_eq!(emb.slug(), "fake");
        assert_eq!(emb.dimension(), 64);
        let a = emb
            .embed("database migration rollback")
            .await
            .expect("embed");
        let b = emb
            .embed("database migration rollback")
            .await
            .expect("embed");
        assert_eq!(a, b, "same text must embed identically");
        assert_eq!(a.len(), 64);
        let near = emb.embed("database migration plan").await.expect("embed");
        let far = emb
            .embed("gardening cooking travel music")
            .await
            .expect("embed");
        let sim_near = cosine_similarity(&a, &near);
        let sim_far = cosine_similarity(&a, &far);
        assert!(sim_near > sim_far, "near={sim_near} far={sim_far}");
        assert!(
            sim_near > 0.3,
            "shared vocabulary must rank close: {sim_near}"
        );
        // Empty text -> zero vector (similarity 0 against everything).
        let empty = emb.embed("").await.expect("embed");
        assert!(empty.iter().all(|v| *v == 0.0));
        assert_eq!(cosine_similarity(&a, &empty), 0.0);
    }

    #[test]
    fn parse_embedding_response_sorts_by_index() {
        let body = r#"{"object":"list","data":[{"index":1,"embedding":[0.0,1.0]},{"index":0,"embedding":[1.0,0.0]}],"model":"text-embedding-3-small"}"#;
        let v = parse_embedding_response(body).expect("parse");
        assert_eq!(v, vec![1.0, 0.0]);
        assert!(parse_embedding_response("{}").is_err());
        assert!(parse_embedding_response("not json").is_err());
        assert!(parse_embedding_response(r#"{"data":[]}"#).is_err());
    }

    #[test]
    fn embedder_config_debug_redacts_api_key() {
        let cfg = OpenAiEmbedderConfig {
            api_key: "embed-secret-707".to_owned(),
            ..OpenAiEmbedderConfig::default()
        };
        assert!(!format!("{cfg:?}").contains("embed-secret-707"));
    }
}
