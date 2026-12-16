//! Idempotency keys for retryable generation POSTs (D6).
//!
//! Retries exist to survive transient failures — including the
//! header timeout firing *after* the provider already processed
//! (and billed) the generation. On wires whose upstream documents
//! idempotency-key dedupe, one key per logical call lets the
//! provider collapse a retry onto the original request instead of
//! billing twice. The key is generated once in `stream()` before
//! the retry loop and reused verbatim on every attempt
//! (`post_once` receives it); a new logical call gets a new key.
//!
//! Capability per wire (documented in `docs/PROVIDER-MATRIX.md`):
//!
//! | Wire | Key sent |
//! |---|---|
//! | OpenAI-compatible chat (`openai_compatible`) | `Idempotency-Key` |
//! | Responses (`responses`) | `Idempotency-Key` |
//! | Anthropic Messages (`anthropic`) | `Idempotency-Key` |
//! | Gemini (`gemini`) | none — no documented dedupe header |
//! | Bedrock Converse (`bedrock`) | none — Converse has no idempotency parameter; see signing audit below |
//! | Vertex (`vertex`) | none — no Vertex sub-wire documents key dedupe |
//! | Azure Foundry (`azure_foundry`) | none — correlation ids only, no dedupe documented |
//!
//! Bedrock signing audit: requests are SigV4-signed over a fixed
//! header set (`host`, `content-type`, `x-amz-date`, plus the
//! session token when present). An *unsigned* extra header is
//! ignored by AWS signature validation, so sending one would be
//! transport-safe — but Converse offers no idempotency semantics
//! to consume it, so the header would imply protection that does
//! not exist. Signing it instead would widen the canonical header
//! set for zero dedupe benefit. Decision: send none (documented
//! here and in the matrix), revisit if AWS documents a key.
//!
//! Unsupported wires send no header at all: an ignored header
//! must never masquerade as end-to-end deduplication.

/// Header carrying the per-logical-call idempotency key on wires
/// that document dedupe support.
pub const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";

/// Generate one fresh idempotency key for a logical call (OS
/// randomness via `ring`, 16 bytes hex-encoded with a `pc-idem-`
/// prefix). Keys are routing/dedupe hints, not credentials; they
/// are never logged.
#[must_use]
pub fn generate_idempotency_key() -> String {
    use ring::rand::SecureRandom as _;
    let mut buf = [0u8; 16];
    if ring::rand::SystemRandom::new().fill(&mut buf).is_err() {
        // OS randomness failure is exceptional; fall back to a
        // time/pid/counter mix so retries still dedupe within this
        // process instead of failing the turn. Collision risk only
        // matters across processes, where the time+pid differ.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let pid = u64::from(std::process::id());
        let mixed = nanos ^ pid.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        buf[..8].copy_from_slice(&mixed.to_le_bytes());
    }
    let mut key = String::with_capacity(8 + 32);
    key.push_str("pc-idem-");
    for b in buf {
        key.push_str(&format!("{b:02x}"));
    }
    key
}

/// Attach `key` to a request builder when the wire supports
/// idempotency keys (`Some`), or leave the builder untouched
/// (`None` — unsupported wires send no header).
pub(crate) fn apply_idempotency_header(
    builder: reqwest::RequestBuilder,
    key: Option<&str>,
) -> reqwest::RequestBuilder {
    match key {
        Some(k) => builder.header(IDEMPOTENCY_KEY_HEADER, k),
        None => builder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
    use crate::retry::RetryConfig;
    use crate::{CompletionRequest, Provider};
    use futures::StreamExt;
    use primecortex_types::Message;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn fast_retry() -> RetryConfig {
        RetryConfig {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(2),
            jitter: 0.0,
            request_timeout: Some(Duration::from_secs(5)),
            ..RetryConfig::default()
        }
    }

    fn req() -> CompletionRequest {
        CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            reasoning_effort: "max".to_owned(),
            max_tokens: None,
            response_format: None,
        }
    }

    /// Loopback server capturing every request head; the first
    /// `fail_times` hits get `fail_status`, later hits get the
    /// success body. Returns `(base_url, captured_heads)`.
    async fn serve_capturing(
        captured: Arc<Mutex<Vec<String>>>,
        fail_times: u32,
        fail_status: u16,
        ok_body: &str,
        ok_content_type: &str,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let ok_body = ok_body.to_owned();
        let ok_content_type = ok_content_type.to_owned();
        tokio::spawn(async move {
            let mut hits = 0u32;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let captured = Arc::clone(&captured);
                let ok_body = ok_body.clone();
                let ok_content_type = ok_content_type.clone();
                hits += 1;
                let hit = hits;
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n])
                        .chars()
                        .take(4096)
                        .collect::<String>();
                    captured.lock().expect("lock").push(head);
                    let (status, reason, ctype, body) = if hit <= fail_times {
                        (
                            fail_status,
                            "Error",
                            "application/json",
                            "{\"error\":\"boom\"}".to_owned(),
                        )
                    } else {
                        (200, "OK", ok_content_type.as_str(), ok_body.clone())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    fn header_value(head: &str, name: &str) -> Option<String> {
        head.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_owned())
        })
    }

    #[test]
    fn generated_keys_are_unique_and_prefixed() {
        let a = generate_idempotency_key();
        let b = generate_idempotency_key();
        assert!(a.starts_with("pc-idem-"), "{a}");
        assert_eq!(a.len(), 8 + 32, "{a}");
        assert_ne!(a, b);
        // SAFETY-UTF8: `a` is ASCII by construction ("pc-idem-" + hex);
        // allowed at the test fn because attributes on expressions are
        // experimental (stable statements only).
        #[allow(clippy::string_slice)]
        let hex = &a[8..];
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
    }

    #[tokio::test]
    async fn retry_reuses_the_same_idempotency_key() {
        // D6 red/green: 429 then success — both attempts of ONE
        // logical call carry the SAME Idempotency-Key.
        let captured = Arc::new(Mutex::new(Vec::new()));
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
        let base = serve_capturing(Arc::clone(&captured), 1, 429, sse, "text/event-stream").await;
        let p = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: base,
            api_key: "test-key".to_owned(),
            model: "test-model".to_owned(),
            slug: "test".to_owned(),
            retry: fast_retry(),
        });
        let mut stream = p.stream(req()).await.expect("stream after retry");
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            events.push(ev.expect("event"));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, crate::ProviderEvent::TextDelta(t) if t == "hi")),
            "events: {events:?}"
        );
        let heads = captured.lock().expect("lock").clone();
        assert_eq!(heads.len(), 2, "one 429 then success: {heads:?}");
        let k0 =
            header_value(&heads[0], IDEMPOTENCY_KEY_HEADER).expect("first attempt carries the key");
        let k1 = header_value(&heads[1], IDEMPOTENCY_KEY_HEADER).expect("retry carries the key");
        assert!(!k0.is_empty());
        assert_eq!(k0, k1, "retry must reuse the logical call's key");
    }

    #[tokio::test]
    async fn unsupported_wire_sends_no_idempotency_header() {
        // D6: Gemini documents no dedupe header → retries carry
        // none (an ignored header would fake protection).
        use crate::gemini::{GeminiConfig, GeminiProvider};
        let captured = Arc::new(Mutex::new(Vec::new()));
        let base = serve_capturing(Arc::clone(&captured), 99, 429, "", "application/json").await;
        let p = GeminiProvider::new(GeminiConfig {
            base_url: base,
            api_key: "test-key".to_owned(),
            model: "gemini-test".to_owned(),
            slug: "gemini".to_owned(),
            retry: fast_retry(),
        });
        let err = p.stream(req()).await;
        assert!(err.is_err(), "429 exhausts retries");
        let heads = captured.lock().expect("lock").clone();
        assert_eq!(heads.len(), 3, "all attempts captured: {heads:?}");
        for head in &heads {
            assert!(
                header_value(head, IDEMPOTENCY_KEY_HEADER).is_none(),
                "gemini attempt must send no idempotency key: {head}"
            );
        }
    }
}
