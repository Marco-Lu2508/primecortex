//! Real-Chromium consent fixture test (ignored by default).
//!
//! Serves loopback fixture pages — (a) accept-only, (b) accept +
//! reject, (c) German accept + necessary-only, (d) banner inside an
//! open shadow root — and asserts via a page-side click log which
//! button each consent policy mode actually clicked. Run with:
//! `PRIMECORTEX_CHROMIUM=/usr/bin/chromium cargo test -p primecortex-tools consent_policy_real_chromium_fixtures -- --ignored`
use super::*;

fn fixture_html(path: &str) -> &'static str {
    const LOG: &str = "<script>window.__clickLog=[];window.__log=function(s){window.__clickLog.push(s);};</script>";
    let btn = |label: &str| {
        format!(
            "<button style=\"width:180px;height:44px\" onclick=\"window.__log('{label}')\">{label}</button>"
        )
    };
    let banner = |inner: String| {
        format!(
            "<div id=\"cookie-consent\" style=\"position:fixed;bottom:0;left:0;background:#fff;padding:8px\">{inner}</div>"
        )
    };
    match path {
        "/b" => Box::leak(
            format!(
                "<html><head><title>b</title></head><body>{LOG}{}</body></html>",
                banner(format!("{}{}", btn("Accept all"), btn("Reject all")))
            )
            .into_boxed_str(),
        ),
        "/c" => Box::leak(
            format!(
                "<html><head><title>c</title></head><body>{LOG}{}</body></html>",
                banner(format!("{}{}", btn("Alle akzeptieren"), btn("Nur notwendige")))
            )
            .into_boxed_str(),
        ),
        "/d" => Box::leak(
            format!(
                "<html><head><title>d</title></head><body>{LOG}<div id=\"host\"></div><script>const r=document.getElementById('host').attachShadow({{mode:'open'}});const d=document.createElement('div');d.id='cookie-consent';d.style.cssText='position:fixed;bottom:0;left:0;background:#fff';d.innerHTML='<button style=\"width:180px;height:44px\" onclick=\"window.__log(\\'Accept all\\')\">Accept all</button><button style=\"width:180px;height:44px\" onclick=\"window.__log(\\'Reject all\\')\">Reject all</button>';r.appendChild(d);</script></body></html>"
            )
            .into_boxed_str(),
        ),
        _ => Box::leak(
            format!(
                "<html><head><title>a</title></head><body>{LOG}{}</body></html>",
                banner(btn("Accept all").to_owned())
            )
            .into_boxed_str(),
        ),
    }
}

/// Drop guard for the fixture session (T28 F3): a failing
/// assertion panics past the explicit close at the test end, and
/// without this guard the shared Chromium (and its profile dir)
/// would outlive the test. On drop — panic unwinds included —
/// the session is removed from the registry and shut down.
struct ConsentSessionGuard;

impl Drop for ConsentSessionGuard {
    fn drop(&mut self) {
        let _ = web_browser_close("consent-fixture");
    }
}

async fn load_and_handle(
    arc: &Arc<tokio::sync::Mutex<BrowserSession>>,
    url: &str,
    policy: ConsentPolicy,
) -> (Option<ConsentReport>, Vec<String>) {
    let mut sess = arc.lock().await;
    let _ = sess
        .cdp("Page.navigate", serde_json::json!({ "url": url }))
        .await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    let report = handle_consent_banner_with_policy(&mut sess, policy).await;
    let raw = eval_string(&mut sess, "JSON.stringify(window.__clickLog || [])")
        .await
        .unwrap_or_default();
    let log: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
    (report, log)
}

#[tokio::test]
#[ignore = "needs a real Chromium binary via PRIMECORTEX_CHROMIUM env var"]
async fn consent_policy_real_chromium_fixtures() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    if std::env::var("PRIMECORTEX_CHROMIUM")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
    {
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fixture");
    let addr = listener.local_addr().expect("fixture addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = req
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_owned();
                let body = fixture_html(&path);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });
    let base = format!("http://{addr}");
    // Production opt-in: allowlist exactly this fixture server's
    // origin for the session, so every guard layer (filtering
    // proxy, CDP Fetch verdict) lets the loopback pages load.
    // No global flag flip — the flag setter stays for the
    // in-process seams that still need it.
    let fixture_allowlist =
        Arc::new(PrivateOriginAllowlist::from_origin(&base).expect("fixture origin allowlist"));
    web_browser_open_with(
        "consent-fixture",
        Some(&format!("{base}/a")),
        None,
        1280,
        800,
        fixture_allowlist,
    )
    .await
    .expect("open shared chromium");
    // Declared after the session exists and dropped with every
    // exit path (assert panics included): closes the fixture
    // Chromium instead of leaking it into the test process.
    let _session_guard = ConsentSessionGuard;
    let arc = lookup_web_browser("consent-fixture").expect("lookup fixture session");
    // (path, label a RejectOnly click may produce; "" = none)
    let cases: [(&str, &str); 4] = [
        ("/a", ""),
        ("/b", "Reject all"),
        ("/c", "Nur notwendige"),
        ("/d", "Reject all"),
    ];
    for (path, reject_label) in cases {
        let url = format!("{base}{path}");
        let (report, log) = load_and_handle(&arc, &url, ConsentPolicy::Report).await;
        assert!(log.is_empty(), "{path} Report clicked {log:?}");
        let report = report.unwrap_or_else(|| panic!("{path} Report must detect banner"));
        assert!(
            report
                .buttons
                .iter()
                .any(|b| b.kind == ConsentButtonKind::Accept),
            "{path} Report buttons: {:?}",
            report
                .buttons
                .iter()
                .map(|b| b.label.clone())
                .collect::<Vec<_>>()
        );
        let (report, log) = load_and_handle(&arc, &url, ConsentPolicy::RejectOnly).await;
        let expected: Vec<String> = if reject_label.is_empty() {
            Vec::new()
        } else {
            vec![reject_label.to_owned()]
        };
        assert_eq!(log, expected, "{path} RejectOnly click log");
        assert_eq!(
            report.expect("detected").action.as_deref(),
            (!reject_label.is_empty()).then_some("rejected"),
            "{path} RejectOnly action"
        );
        let (report, log) = load_and_handle(&arc, &url, ConsentPolicy::Off).await;
        assert!(report.is_none(), "{path} Off must not detect");
        assert!(log.is_empty(), "{path} Off clicked {log:?}");
    }
    let _ = web_browser_close("consent-fixture");
}
