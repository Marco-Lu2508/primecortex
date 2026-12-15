//! Regression tests for the plugin OAuth callback hardening:
//! the attacker-controlled `error`/`error_description` query values
//! must never break out of the payload data block or the heading
//! text, the bootstrapping script is a constant, and the response
//! carries a hash-based CSP that needs no `'unsafe-inline'`.

use super::*;

async fn serve(state: Arc<WebState>) -> (String, tokio::task::AbortHandle) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (format!("http://{addr}"), srv.abort_handle())
}

fn fake_state() -> Arc<WebState> {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let runner: Arc<dyn TurnRunner> = Arc::new(AgentTurnRunner::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Default::default(),
    ));
    Arc::new(WebState::new(
        store,
        runner,
        "fake",
        "m",
        None::<String>,
        "/tmp",
    ))
}

/// H1: the reflected-XSS payload must stay escaped inside the JSON
/// data block, quotes escaped in title/message, and the inline
/// script must be the constant bootstrap whose sha256 hash is in
/// this response's own CSP.
///
/// Fails on the pre-fix code: `</script><script>alert(1)</script>`
/// appears raw in the body.
#[tokio::test]
async fn oauth_callback_escapes_reflected_error_payload() {
    let (base, abort) = serve(fake_state()).await;
    let client = reqwest::Client::new();
    let payload = "</script><script>alert(1)</script>";
    let resp = client
        .get(format!("{base}/api/plugins/oauth/callback"))
        .query(&[("error", "x"), ("error_description", payload)])
        .send()
        .await
        .expect("callback");
    assert_eq!(resp.status(), 400);
    let csp = resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .expect("callback CSP")
        .to_owned();
    let body = resp.text().await.expect("body");

    // No raw breakout anywhere in the document.
    assert!(
        !body.contains(payload),
        "raw payload leaked into body:\n{body}"
    );
    // The JSON data block carries the escaped form.
    assert!(
        body.contains(r#"<script type="application/json" id="oauth-payload">"#),
        "json data block missing:\n{body}"
    );
    assert!(
        body.contains("\\u003c/script\\u003e"),
        "escaped closing tag missing:\n{body}"
    );

    // The bootstrapping script is the constant; its sha256 hash is
    // in the response CSP (recomputed from the served bytes).
    let script = body
        .split("<script>")
        .nth(1)
        .and_then(|rest| rest.split("</script>").next())
        .expect("constant script present");
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(script.as_bytes());
    let b64 = {
        const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in hash.chunks(3) {
            let n = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    };
    assert!(
        csp.contains(&format!("'sha256-{b64}'")),
        "CSP must carry script hash:\n{csp}"
    );
    let script_src = csp
        .split("script-src")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .expect("script-src directive");
    assert!(
        !script_src.contains("'unsafe-inline'"),
        "script-src must not need unsafe-inline:\n{csp}"
    );
    // postMessage is scoped to this origin, never the wildcard.
    assert!(body.contains("window.opener.postMessage(p,location.origin)"));
    assert!(!body.contains("postMessage(") || !body.contains(",\"*\")"));
    abort.abort();
}

/// H1(d): double and single quotes are escaped in the visible
/// title/message text as well.
#[tokio::test]
async fn oauth_callback_escapes_quotes_in_title_and_message() {
    let (base, abort) = serve(fake_state()).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/api/plugins/oauth/callback"))
        .query(&[("error", "a\"b'c"), ("error_description", "d\"e'f")])
        .send()
        .await
        .expect("callback");
    let body = resp.text().await.expect("body");
    assert!(body.contains("&quot;"), "double quote not escaped:\n{body}");
    assert!(body.contains("&#39;"), "single quote not escaped:\n{body}");
    abort.abort();
}
