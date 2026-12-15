//! Local capability probes (library functions, honest by construction).
//!
//! These are deliberately small, single-shot HTTP checks a caller (the
//! CLI's `doctor`/`models` surfaces) can run to learn what an endpoint
//! actually exposes, instead of guessing from configuration:
//!
//! - [`probe_openai_models`]: `GET {base}/models` on an
//!   OpenAI-compatible endpoint; returns the advertised model ids.
//! - [`probe_ollama`]: `GET {base}/api/tags` on a local Ollama server,
//!   then `POST {base}/api/show` per model to read its reported
//!   `capabilities` (`tools`, `embedding`, ... when present).
//!
//! Both return `Err` with the reason (status / transport / parse) on
//! failure and never panic; a per-model `/api/show` failure inside
//! [`probe_ollama`] degrades to an empty capability list for that model
//! rather than failing the whole probe. Nothing here is cached or
//! retried — a probe is a fresh question each time, and the caller
//! decides what to do with the answer. Tests use loopback fixtures
//! only; no real endpoint is ever contacted by the test suite.

use crate::http_client::http_client_with_request_timeout;
use crate::wire_error::status_error_internal;
use primecortex_types::{PrimeCortexError, Result};
use std::time::Duration;

/// Per-request timeout for a single probe call.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// One Ollama model as reported by `GET /api/tags` + `POST /api/show`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OllamaModelInfo {
    /// Model name/tag, e.g. `llama3.1:8b`.
    pub name: String,
    /// Capabilities the server reports for this model (`tools`,
    /// `embedding`, `completion`, ...); empty when `/api/show` did not
    /// report any (older servers, or a failed show call).
    pub capabilities: Vec<String>,
}

fn probe_client() -> Result<reqwest::Client> {
    // Shared builder (connect timeout + SSL_CERT_FILE, D12); the
    // per-probe total bound is applied around each call below
    // instead of as a client-wide total timeout.
    http_client_with_request_timeout(Some(PROBE_TIMEOUT))
}

async fn get_json(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    what: &str,
) -> Result<serde_json::Value> {
    let attempt = async {
        let mut req = client.get(url);
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| PrimeCortexError::ProviderDetailed {
                status: e.status().map(|s| s.as_u16()),
                message: format!("{what} request failed: {e}"),
            })?;
        if !resp.status().is_success() {
            return Err(status_error_internal(resp, what).await.into_prime());
        }
        // PROV-6: capped body read (whole attempt is timeout-wrapped).
        crate::http_client::read_json_capped(resp)
            .await
            .map_err(|e| PrimeCortexError::ProviderDetailed {
                status: Some(200),
                message: format!("invalid {what} response: {e}"),
            })
    };
    match tokio::time::timeout(PROBE_TIMEOUT, attempt).await {
        Ok(result) => result,
        Err(_) => Err(PrimeCortexError::ProviderDetailed {
            status: None,
            message: format!("{what} timed out after {PROBE_TIMEOUT:?}"),
        }),
    }
}

/// Parse an OpenAI-compatible `GET /models` body into model ids,
/// skipping entries without a string `id`.
fn parse_openai_model_ids(body: &serde_json::Value) -> Vec<String> {
    let Some(data) = body.get("data").and_then(|d| d.as_array()) else {
        return Vec::new();
    };
    data.iter()
        .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(ToOwned::to_owned))
        .collect()
}

/// Parse an Ollama `GET /api/tags` body into model names, skipping
/// entries without a string `name`.
fn parse_ollama_tag_names(body: &serde_json::Value) -> Vec<String> {
    let Some(models) = body.get("models").and_then(|m| m.as_array()) else {
        return Vec::new();
    };
    models
        .iter()
        .filter_map(|m| {
            m.get("name")
                .and_then(|n| n.as_str())
                .map(ToOwned::to_owned)
        })
        .collect()
}

/// Parse an Ollama `POST /api/show` body into its capability strings
/// (empty when the field is absent or holds no strings).
fn parse_ollama_capabilities(body: &serde_json::Value) -> Vec<String> {
    let Some(caps) = body.get("capabilities").and_then(|c| c.as_array()) else {
        return Vec::new();
    };
    caps.iter()
        .filter_map(|c| c.as_str().map(ToOwned::to_owned))
        .collect()
}

/// Probe an OpenAI-compatible endpoint: `GET {base_url}/models`.
///
/// `api_key` is sent as a bearer token when non-empty (local servers
/// that need none pass `""`). Returns the advertised model ids in the
/// order the endpoint reported them. Any failure is an `Err` with the
/// reason — never an empty list pretending success: a 2xx body without
/// a `data` array parses to an empty list, everything else errors.
pub async fn probe_openai_models(base_url: &str, api_key: &str) -> Result<Vec<String>> {
    let client = probe_client()?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let body = get_json(&client, &url, api_key, "models probe").await?;
    Ok(parse_openai_model_ids(&body))
}

/// Probe a local Ollama server: `GET {base_url}/api/tags`, then
/// `POST {base_url}/api/show` per model for its capabilities.
///
/// A model whose `/api/show` call fails (non-2xx, transport, parse)
/// still appears in the result with an empty capability list — the
/// tag listing is the ground truth for *which* models exist. If the
/// tag listing itself fails, the whole probe is an `Err`.
pub async fn probe_ollama(base_url: &str) -> Result<Vec<OllamaModelInfo>> {
    let client = probe_client()?;
    let base = base_url.trim_end_matches('/');
    let tags_url = format!("{base}/api/tags");
    let tags = get_json(&client, &tags_url, "", "ollama tags probe").await?;
    let mut out = Vec::new();
    for name in parse_ollama_tag_names(&tags) {
        let show_url = format!("{base}/api/show");
        let body = serde_json::json!({ "name": name });
        let show_attempt = async {
            let resp = client.post(&show_url).json(&body).send().await;
            match resp {
                Ok(resp) if resp.status().is_success() => {
                    match crate::http_client::read_json_capped(resp).await {
                        Ok(doc) => parse_ollama_capabilities(&doc),
                        Err(_) => Vec::new(),
                    }
                }
                _ => Vec::new(),
            }
        };
        let capabilities: Vec<String> = tokio::time::timeout(PROBE_TIMEOUT, show_attempt)
            .await
            .unwrap_or_default();
        out.push(OllamaModelInfo { name, capabilities });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn parses_fixture_bodies() {
        let models: serde_json::Value = serde_json::from_str(
            r#"{"object":"list","data":[{"id":"m1"},{"id":"m2"},{"nope":true}]}"#,
        )
        .expect("json");
        assert_eq!(parse_openai_model_ids(&models), vec!["m1", "m2"]);
        assert!(parse_openai_model_ids(&serde_json::json!({})).is_empty());

        let tags: serde_json::Value =
            serde_json::from_str(r#"{"models":[{"name":"a:1"},{"name":"b"},{"x":1}]}"#)
                .expect("json");
        assert_eq!(parse_ollama_tag_names(&tags), vec!["a:1", "b"]);

        let show: serde_json::Value =
            serde_json::from_str(r#"{"capabilities":["completion","tools","embedding"]}"#)
                .expect("json");
        assert_eq!(
            parse_ollama_capabilities(&show),
            vec!["completion", "tools", "embedding"]
        );
        assert!(parse_ollama_capabilities(&serde_json::json!({})).is_empty());
    }

    /// Loopback fixture server: answers by request path, records the
    /// paths it saw. 127.0.0.1 only, synthetic bodies, no real network.
    async fn serve_by_path(
        routes: Vec<(&'static str, u16, &'static str)>,
        seen: Arc<Mutex<Vec<String>>>,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen);
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = text
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/")
                        .to_owned();
                    seen.lock().expect("lock").push(path.clone());
                    let (status, body) = routes
                        .iter()
                        .find(|(p, _, _)| *p == path)
                        .map(|(_, s, b)| (*s, *b))
                        .unwrap_or((404, "{\"error\":\"no fixture route\"}"));
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn probe_openai_models_reads_ids_from_loopback() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = serve_by_path(
            vec![(
                "/models",
                200,
                "{\"data\":[{\"id\":\"anthropic/claude-sonnet-4\"},{\"id\":\"m2\"}]}",
            )],
            Arc::clone(&seen),
        )
        .await;
        let ids = probe_openai_models(&base, "test-key").await.expect("probe");
        assert_eq!(ids, vec!["anthropic/claude-sonnet-4", "m2"]);
        assert_eq!(*seen.lock().expect("lock"), vec!["/models"]);
    }

    #[tokio::test]
    async fn probe_openai_models_errors_on_non_2xx() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = serve_by_path(
            vec![("/models", 500, "{\"error\":\"boom\"}")],
            Arc::clone(&seen),
        )
        .await;
        let err = probe_openai_models(&base, "").await.expect_err("must err");
        assert!(
            matches!(
                &err,
                PrimeCortexError::ProviderDetailed {
                    status: Some(500),
                    ..
                }
            ),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn probe_ollama_lists_tags_with_show_capabilities() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = serve_by_path(
            vec![
                (
                    "/api/tags",
                    200,
                    "{\"models\":[{\"name\":\"llama3.1:8b\"},{\"name\":\"nomic-embed-text\"}]}",
                ),
                (
                    "/api/show",
                    200,
                    "{\"capabilities\":[\"completion\",\"tools\"]}",
                ),
            ],
            Arc::clone(&seen),
        )
        .await;
        let models = probe_ollama(&base).await.expect("probe");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name, "llama3.1:8b");
        assert_eq!(models[0].capabilities, vec!["completion", "tools"]);
        assert_eq!(models[1].name, "nomic-embed-text");
        // tags first, then one show per model.
        assert_eq!(
            *seen.lock().expect("lock"),
            vec!["/api/tags", "/api/show", "/api/show"]
        );
    }

    #[tokio::test]
    async fn probe_ollama_survives_failing_show() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = serve_by_path(
            vec![
                ("/api/tags", 200, "{\"models\":[{\"name\":\"only-model\"}]}"),
                ("/api/show", 500, "{\"error\":\"boom\"}"),
            ],
            Arc::clone(&seen),
        )
        .await;
        let models = probe_ollama(&base).await.expect("probe");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name, "only-model");
        assert!(models[0].capabilities.is_empty());
    }

    #[tokio::test]
    async fn probe_ollama_errors_when_tags_fail() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = serve_by_path(
            vec![("/api/tags", 503, "{\"error\":\"down\"}")],
            Arc::clone(&seen),
        )
        .await;
        let err = probe_ollama(&base).await.expect_err("must err");
        assert!(
            matches!(
                &err,
                PrimeCortexError::ProviderDetailed {
                    status: Some(503),
                    ..
                }
            ),
            "got {err:?}"
        );
    }
}
