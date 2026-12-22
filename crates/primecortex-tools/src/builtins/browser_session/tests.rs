use super::session::{MAX_BROWSER_SESSIONS, reap_expired_browser_sessions};
use super::*;

#[test]
fn ax_tree_extractor_assigns_compact_refs_and_skips_ignored_nodes() {
    let nodes = vec![
        serde_json::json!({"role":{"value":"StaticText"},"name":{"value":"Hello"},"backendDOMNodeId":1}),
        serde_json::json!({"ignored":true,"role":{"value":"button"},"name":{"value":"Hidden"},"backendDOMNodeId":2}),
        serde_json::json!({"role":{"value":"textbox"},"name":{"value":"Search"},"backendDOMNodeId":10}),
        serde_json::json!({"role":{"value":"button"},"name":{"value":"Submit"},"backendDOMNodeId":11}),
    ];
    let refs = extract_interactive_ax_refs(&nodes, 50);
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].ref_id, "@e1");
    assert_eq!(refs[0].role, "textbox");
    assert_eq!(refs[0].name, "Search");
    assert_eq!(refs[1].ref_id, "@e2");
    assert_eq!(refs[1].backend_node_id, 11);
}

#[test]
fn base64_decoder_roundtrips_known_bytes() {
    assert_eq!(decode_base64_std("SGVsbG8=").expect("b64"), b"Hello");
    assert_eq!(decode_base64_std("YWJj").expect("b64"), b"abc");
}

#[test]
fn browser_open_definition_is_ephemeral_approval_free_but_mutating() {
    let def = BrowserOpenTool.definition();
    assert_eq!(def.name, "browser.open");
    assert!(!def.requires_approval, "ephemeral opens need no approval");
    assert!(def.mutates);
}

#[tokio::test]
async fn browser_open_rejects_profile_dir_naming_open_profile() {
    let ctx = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "browser-test".into(),
    };
    let err = BrowserOpenTool
        .run(&ctx, serde_json::json!({"profile_dir": "some-profile"}))
        .await
        .expect_err("persistent profile attach must refuse before any launch");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
    assert!(
        format!("{err}").contains("browser.open_profile"),
        "rejection must name the persistent-profile tool, got: {err}"
    );
}

#[test]
fn profile_name_validation_table() {
    for ok in ["work", "Team-1_2", "a", "A0_-x", &"x".repeat(64)] {
        assert_eq!(validate_profile_name(ok).expect("valid name"), ok);
    }
    for bad in [
        "",
        "..",
        "../escape",
        "a/b",
        "a\\b",
        "a b",
        "a.b",
        ".hidden",
        "a:b",
        "café",
        // SAFETY-UTF8: `"x".repeat(65)` is ASCII; both ends are boundaries.
        #[allow(clippy::string_slice)]
        &"x".repeat(65)[..],
    ] {
        let err = validate_profile_name(bad).expect_err("invalid name must refuse");
        assert!(
            matches!(err, PrimeCortexError::InvalidInput(_)),
            "{bad:?} -> {err:?}"
        );
    }
}

#[test]
fn profile_dir_is_confined_under_browser_profiles() {
    let data = std::path::Path::new("data-root");
    let dir = resolve_profile_dir(data, "work").expect("valid profile");
    assert_eq!(dir, data.join("browser-profiles").join("work"));
    assert_eq!(dir.parent(), Some(data.join("browser-profiles").as_path()));
    for bad in ["..", "../escape", "a/b", ""] {
        assert!(resolve_profile_dir(data, bad).is_err(), "{bad:?}");
    }
}

#[test]
fn browser_data_dir_resolution_mirrors_cli_chain() {
    let cwd = std::path::Path::new("ws");
    assert_eq!(
        resolve_browser_data_dir(
            Some(std::ffi::OsString::from("explicit-data")),
            Some(std::ffi::OsString::from("xdg")),
            cwd,
        ),
        PathBuf::from("explicit-data")
    );
    assert_eq!(
        resolve_browser_data_dir(
            Some(std::ffi::OsString::from("")),
            Some(std::ffi::OsString::from("xdg")),
            cwd,
        ),
        PathBuf::from("xdg").join("primecortex")
    );
    assert_eq!(
        resolve_browser_data_dir(None, None, cwd),
        cwd.join("primecortex-data")
    );
}

#[test]
fn browser_open_profile_definition_is_approval_gated_and_mutating() {
    let def = BrowserOpenProfileTool.definition();
    assert_eq!(def.name, "browser.open_profile");
    assert!(def.requires_approval);
    assert!(def.mutates);
}

#[test]
fn browser_screenshot_definition_is_read_only_session_tool() {
    let def = BrowserScreenshotTool.definition();
    assert_eq!(def.name, "browser.screenshot");
    assert!(!def.requires_approval);
    // TOOLS-12: screenshot writes/truncates a workspace file, so it
    // must declare mutates (checkpoint/ledger/parallel safety).
    assert!(def.mutates, "screenshot writes a file and must mutate");
}

#[test]
fn browser_snapshot_and_close_declare_mutation_honestly() {
    // TOOLS-12: snapshot can click a consent-reject button and close
    // kills a session; neither may claim to be a pure read.
    assert!(BrowserSnapshotTool.definition().mutates);
    assert!(BrowserCloseTool.definition().mutates);
}

/// Fake-CDP consent case: the scan-JS evaluate returns `candidates`
/// as JSON, mouse presses and scan count are recorded, a fake shared
/// session is planted and one policy handling runs against it.
async fn run_consent_case(
    candidates: &[(f64, f64, &str)],
    policy: ConsentPolicy,
) -> (Option<ConsentReport>, Vec<(f64, f64)>, usize) {
    use futures::{SinkExt, StreamExt};
    use std::sync::{Arc as StdArc, Mutex as StdMutex};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let _guard = fake_shared_lock().lock().await;
    let candidates_json = serde_json::to_string(
        &candidates
            .iter()
            .map(|(x, y, l)| serde_json::json!({"x": x, "y": y, "label": l}))
            .collect::<Vec<_>>(),
    )
    .expect("candidates json");
    let pressed: StdArc<StdMutex<Vec<(f64, f64)>>> = StdArc::new(StdMutex::new(Vec::new()));
    let scans: StdArc<StdMutex<usize>> = StdArc::new(StdMutex::new(0));
    let pressed_srv = StdArc::clone(&pressed);
    let scans_srv = StdArc::clone(&scans);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let pressed_c = StdArc::clone(&pressed_srv);
            let scans_c = StdArc::clone(&scans_srv);
            let cand_c = candidates_json.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let Ok(req) = serde_json::from_str::<serde_json::Value>(&txt) else {
                        continue;
                    };
                    let Some(id) = req.get("id").and_then(|v| v.as_i64()) else {
                        continue;
                    };
                    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    if method == "Input.dispatchMouseEvent"
                        && req.pointer("/params/type").and_then(|v| v.as_str())
                            == Some("mousePressed")
                    {
                        let x = req
                            .pointer("/params/x")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        let y = req
                            .pointer("/params/y")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        if let Ok(mut g) = pressed_c.lock() {
                            g.push((x, y));
                        }
                    }
                    let result = if method == "Runtime.evaluate" {
                        let expr = req
                            .pointer("/params/expression")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let value = if expr.contains("pcx_consent_scan") {
                            if let Ok(mut g) = scans_c.lock() {
                                *g += 1;
                            }
                            cand_c.clone()
                        } else {
                            String::new()
                        };
                        serde_json::json!({"result": {"type": "string", "value": value}})
                    } else {
                        serde_json::json!({})
                    };
                    let _ = ws
                        .send(Message::Text(
                            serde_json::json!({"id": id, "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
            });
        }
    });
    let ws_url = format!("ws://{addr}/devtools/page/fake");
    plant_fake_shared_session(&ws_url).await.expect("plant");
    let arc = lookup_web_browser("shared").expect("lookup");
    let mut sess = arc.lock().await;
    let report = handle_consent_banner_with_policy(&mut sess, policy).await;
    drop(sess);
    let _ = web_browser_close("shared");
    let presses = pressed.lock().expect("press log").clone();
    let n_scans = *scans.lock().expect("scan count");
    (report, presses, n_scans)
}

#[tokio::test]
async fn consent_policy_never_clicks_accept_and_reject_only_clicks_reject() {
    // (a) accept-only banner.
    let accept_only = [(100.0, 40.0, "Accept all")];
    let (report, presses, scans) = run_consent_case(&accept_only, ConsentPolicy::Report).await;
    assert!(presses.is_empty(), "Report must click nothing: {presses:?}");
    assert_eq!(scans, 1);
    let report = report.expect("banner detected in Report");
    assert_eq!(report.buttons.len(), 1);
    assert_eq!(report.buttons[0].kind, ConsentButtonKind::Accept);
    assert!(report.action.is_none());
    let (report, presses, _) = run_consent_case(&accept_only, ConsentPolicy::RejectOnly).await;
    assert!(presses.is_empty(), "no reject button: nothing clicked");
    assert!(report.expect("detected").action.is_none());

    // (b) accept + reject: Report clicks nothing; RejectOnly clicks
    // exactly the reject button at its recorded coordinates.
    let both = [(100.0, 40.0, "Accept all"), (220.0, 40.0, "Reject all")];
    let (report, presses, _) = run_consent_case(&both, ConsentPolicy::Report).await;
    assert!(presses.is_empty(), "Report must click nothing: {presses:?}");
    let report = report.expect("detected");
    assert_eq!(report.buttons[1].kind, ConsentButtonKind::Reject);
    let (report, presses, _) = run_consent_case(&both, ConsentPolicy::RejectOnly).await;
    assert_eq!(presses, vec![(220.0, 40.0)], "only reject clicked");
    let report = report.expect("detected");
    assert_eq!(report.action.as_deref(), Some("rejected"));
    assert_eq!(report.clicked_label.as_deref(), Some("Reject all"));

    // (c) German labels.
    let german = [
        (100.0, 40.0, "Alle akzeptieren"),
        (220.0, 40.0, "Nur notwendige"),
    ];
    let (report, presses, _) = run_consent_case(&german, ConsentPolicy::RejectOnly).await;
    assert_eq!(presses, vec![(220.0, 40.0)], "German reject clicked");
    let report = report.expect("detected");
    assert_eq!(report.buttons[0].kind, ConsentButtonKind::Accept);
    assert_eq!(report.buttons[1].kind, ConsentButtonKind::Reject);

    // (d) shadow-root candidates arrive through the same scan path.
    let shadow = [
        (120.0, 60.0, "Accept all cookies"),
        (260.0, 60.0, "Only necessary"),
    ];
    let (_, presses, _) = run_consent_case(&shadow, ConsentPolicy::Report).await;
    assert!(presses.is_empty(), "shadow Report clicks nothing");
    let (report, presses, _) = run_consent_case(&shadow, ConsentPolicy::RejectOnly).await;
    assert_eq!(presses, vec![(260.0, 60.0)], "shadow reject clicked");
    assert_eq!(
        report.expect("detected").action.as_deref(),
        Some("rejected")
    );

    // Off: no scan at all.
    let (report, presses, scans) = run_consent_case(&both, ConsentPolicy::Off).await;
    assert!(report.is_none());
    assert!(presses.is_empty());
    assert_eq!(scans, 0, "Off must not evaluate the scan JS");
}

#[test]
fn consent_policy_env_parse_table() {
    use ConsentPolicy::{Off, RejectOnly, Report};
    assert_eq!(ConsentPolicy::parse(None), Report);
    assert_eq!(ConsentPolicy::parse(Some("")), Report);
    assert_eq!(ConsentPolicy::parse(Some("report")), Report);
    assert_eq!(ConsentPolicy::parse(Some(" REPORT ")), Report);
    assert_eq!(ConsentPolicy::parse(Some("reject")), RejectOnly);
    assert_eq!(ConsentPolicy::parse(Some("RejectOnly")), RejectOnly);
    assert_eq!(ConsentPolicy::parse(Some("off")), Off);
    assert_eq!(ConsentPolicy::parse(Some("bogus")), Report);
    assert!(ConsentPolicy::is_known(Some("reject")));
    assert!(!ConsentPolicy::is_known(Some("bogus")));
    assert!(ConsentPolicy::is_known(None));
}

#[test]
fn consent_label_classification_table() {
    use ConsentButtonKind::{Accept, Reject, Settings, Unknown};
    for label in [
        "Accept all",
        "accept",
        " ACCEPT ALL COOKIES! ",
        "I agree",
        "Alle akzeptieren",
        "Zustimmen",
        "ok, verstanden",
        "Accepter tout",
        "Acceptance of cookies is required to continue reading this article today",
    ] {
        let expect = if label.starts_with("Acceptance") {
            Unknown
        } else {
            Accept
        };
        assert_eq!(classify_consent_label(label), expect, "{label:?}");
    }
    for label in [
        "Reject all",
        "Reject all cookies",
        "Decline",
        "Only necessary",
        "Necessary only",
        "Continue without accepting",
        "Accept necessary only",
        "Alle ablehnen",
        "Nur notwendige",
        "Nur essenzielle Cookies",
        "Tout refuser",
        "Rechazar todo",
        "Rifiuta tutto",
        "Alles weigeren",
    ] {
        assert_eq!(classify_consent_label(label), Reject, "{label:?}");
    }
    for label in ["Cookie settings", "Manage preferences", "Einstellungen"] {
        assert_eq!(classify_consent_label(label), Settings, "{label:?}");
    }
    for label in ["Subscribe", "Sign in", "Read more"] {
        assert_eq!(classify_consent_label(label), Unknown, "{label:?}");
    }
}

#[test]
fn consent_report_dedupes_selects_reject_and_serializes() {
    let report = report_from_candidates(vec![
        ConsentCandidate {
            label: "Accept all".into(),
            x: 10.0,
            y: 20.0,
        },
        ConsentCandidate {
            label: "accept all".into(),
            x: 30.0,
            y: 20.0,
        },
        ConsentCandidate {
            label: "Reject all".into(),
            x: 50.0,
            y: 20.0,
        },
    ])
    .expect("report");
    assert_eq!(report.buttons.len(), 2, "duplicate label deduped");
    assert_eq!(select_reject_index(&report), Some(1));
    let json = report.to_json();
    assert_eq!(json["detected"], true);
    assert_eq!(json["buttons"][0]["kind"], "accept");
    assert_eq!(json["buttons"][1]["kind"], "reject");
    assert_eq!(json["buttons"][1]["ref"], "Reject all");
    assert!(json.get("action").is_none());
}

/// Minimal fake-CDP WebSocket server for session-ownership tests:
/// answers evaluates with empty strings, AX tree with no nodes.
async fn start_fake_cdp_for_ownership() -> std::net::SocketAddr {
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                use futures::{SinkExt, StreamExt};
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let Ok(req) = serde_json::from_str::<serde_json::Value>(&txt) else {
                        continue;
                    };
                    let Some(id) = req.get("id").and_then(|v| v.as_i64()) else {
                        continue;
                    };
                    let result = match req.get("method").and_then(|v| v.as_str()) {
                        Some("Runtime.evaluate") => {
                            serde_json::json!({"result": {"type": "string", "value": ""}})
                        }
                        Some("Accessibility.getFullAXTree") => serde_json::json!({"nodes": []}),
                        _ => serde_json::json!({}),
                    };
                    let _ = ws
                        .send(Message::Text(
                            serde_json::json!({"id": id, "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn get_owned_session_rejects_other_owner_and_silent_fallbacks() {
    let _guard = fake_shared_lock().lock().await;
    let addr = start_fake_cdp_for_ownership().await;
    let ws_url = format!("ws://{addr}/devtools/page/fake");
    plant_fake_session("victim-owner-session", &ws_url, None)
        .await
        .expect("plant victim");
    plant_fake_session("shared", &ws_url, None)
        .await
        .expect("plant shared");

    let attacker = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "attacker-session".into(),
    };
    // Exact key, wrong owner: never serve another session's browser.
    let err = match get_owned_session(&attacker, "victim-owner-session").await {
        Ok(_) => panic!("other owner's session must be refused"),
        Err(e) => e,
    };
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
    // Missing own key: no silent fallback to "shared" anymore.
    let err = match get_owned_session(&attacker, "attacker-session").await {
        Ok(_) => panic!("missing session must not fall back to shared"),
        Err(e) => e,
    };
    assert!(matches!(err, PrimeCortexError::NotFound(_)), "got: {err:?}");
    // The owner herself still gets her session.
    let owner_ctx = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "victim-owner-session".into(),
    };
    assert!(
        get_owned_session(&owner_ctx, "victim-owner-session")
            .await
            .is_ok()
    );

    let _ = close_browser_session("victim-owner-session").await;
    let _ = close_browser_session("shared").await;
}

#[tokio::test]
async fn browser_open_refuses_persistent_shared_session() {
    let _guard = fake_shared_lock().lock().await;
    let addr = start_fake_cdp_for_ownership().await;
    let ws_url = format!("ws://{addr}/devtools/page/fake");
    // ephemeral_dir None plants a persistent-profile shared session
    // (the Web UI shape carrying the user's logins).
    plant_fake_session("shared", &ws_url, None)
        .await
        .expect("plant persistent shared");
    let ctx = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "browser-test-open".into(),
    };
    let err = BrowserOpenTool
        .run(&ctx, serde_json::json!({ "session": "shared" }))
        .await
        .expect_err("approval-free open must refuse a persistent shared attach");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
    assert!(
        format!("{err}").contains("browser.open_profile"),
        "refusal must name the approval-gated tool, got: {err}"
    );
    // Without an explicit session the agent gets a private one. This
    // host may have no Chromium: then the launch itself fails, but the
    // user's session is never served and never becomes the default.
    match BrowserOpenTool.run(&ctx, serde_json::json!({})).await {
        Ok(out) => assert_eq!(out.content["session"], "browser-test-open"),
        Err(e) => assert!(!matches!(e, PrimeCortexError::PermissionDenied(_)), "{e:?}"),
    }
    let shared = lookup_web_browser("shared").expect("user session untouched");
    assert!(shared.lock().await.is_persistent());
    let _ = close_browser_session("browser-test-open").await;
    let _ = close_browser_session("shared").await;
}

#[tokio::test]
async fn browser_session_cap_and_idle_ttl_are_enforced() {
    let _guard = fake_shared_lock().lock().await;
    let addr = start_fake_cdp_for_ownership().await;
    let ws_url = format!("ws://{addr}/devtools/page/fake");

    // TTL: backdated session is reaped (and its child stopped).
    plant_fake_session("ttl-victim-session", &ws_url, None)
        .await
        .expect("plant ttl victim");
    {
        let arc = lookup_web_browser("ttl-victim-session").expect("lookup planted ttl victim");
        arc.lock().await.last_used_ms = 0;
    }
    reap_expired_browser_sessions();
    assert!(
        lookup_web_browser("ttl-victim-session").is_err(),
        "idle-expired session must be reaped"
    );

    // Cap: fill the table via the direct plant seam, then a capped
    // insert of a fresh key must be refused.
    for i in 0..MAX_BROWSER_SESSIONS {
        plant_fake_session(&format!("cap-fill-{i}"), &ws_url, None)
            .await
            .expect("plant cap filler");
    }
    plant_fake_session("cap-overflow", &ws_url, None)
        .await
        .expect("plant overflow");
    let overflow_arc = {
        let mut table = sessions_table().lock().expect("table");
        table.remove("cap-overflow").expect("overflow arc")
    };
    let err = match insert_browser_session("cap-overflow-new", overflow_arc) {
        Ok(_) => panic!("insert beyond the session cap must be refused"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("limit"),
        "cap refusal must name the limit, got: {err}"
    );

    for i in 0..MAX_BROWSER_SESSIONS {
        let _ = close_browser_session(&format!("cap-fill-{i}")).await;
    }
}
