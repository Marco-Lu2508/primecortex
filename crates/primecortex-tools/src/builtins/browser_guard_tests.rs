use super::*;

#[test]
fn fetch_verdict_allows_public_hosts() {
    for url in [
        "https://example.com/",
        "http://example.com/path?q=1",
        "https://sub.example.com:443/a",
        "https://user:pass@example.com/",
        // Userinfo is not the host: the real host is public here.
        "https://127.0.0.1@example.com/",
    ] {
        assert_eq!(fetch_verdict(url), FetchVerdict::Allow, "{url}");
    }
}

#[test]
fn fetch_verdict_blocks_private_and_metadata_targets() {
    for url in [
        "http://169.254.169.254/latest/meta-data/",
        "http://localhost/admin",
        "http://foo.localhost/admin",
        "http://127.0.0.1/page",
        "http://10.0.0.5/",
        "http://172.16.0.5/",
        "http://192.168.1.1/",
        "http://[::1]/",
        "http://[fe80::1]/",
        "http://printer.local/",
        "http://svc.internal/",
        // Userinfo trick: real host is the loopback literal.
        "https://example.com@127.0.0.1/",
        "https://example.com@169.254.169.254/latest/meta-data/",
    ] {
        assert_eq!(fetch_verdict(url), FetchVerdict::Block, "{url}");
    }
}

#[test]
fn fetch_verdict_blocks_non_default_ports() {
    for url in [
        "https://example.com:8443/",
        "http://example.com:2379/v2/keys/",
        "https://example.com:22/",
    ] {
        assert_eq!(fetch_verdict(url), FetchVerdict::Block, "{url}");
    }
}

/// Non-network schemes follow the guard's scheme verdict:
/// `parse_http_url` accepts only http/https, so paused data/blob
/// requests block. ws/wss are the exception (TOOLS-15): the
/// filtering proxy validates them at connect time, so the Fetch
/// verdict applies the same host guard to the mapped http(s) URL
/// instead of breaking allowed websocket traffic.
#[test]
fn fetch_verdict_blocks_non_http_schemes() {
    for url in [
        "data:text/html,<h1>x</h1>",
        "blob:https://example.com/1234",
        "ftp://example.com/file",
        "not a url",
        "",
    ] {
        assert_eq!(fetch_verdict(url), FetchVerdict::Block, "{url}");
    }
}

#[test]
fn fetch_verdict_allows_public_ws_and_wss_but_blocks_private() {
    for url in ["ws://example.com/socket", "wss://example.com/socket"] {
        assert_eq!(fetch_verdict(url), FetchVerdict::Allow, "{url}");
    }
    for url in [
        "wss://127.0.0.1/socket",
        "ws://10.0.0.5/socket",
        "wss://169.254.169.254/latest/meta-data/",
        "wss://example.com:8443/socket",
    ] {
        assert_eq!(fetch_verdict(url), FetchVerdict::Block, "{url}");
    }
}

/// Redirect-chain shape: the old navigate-only guard checked only the
/// start URL, so a public page redirecting to the cloud-metadata
/// address sailed through. Per-request verdicts block the hop.
#[test]
fn fetch_verdict_blocks_redirect_hop_to_metadata() {
    let chain = [
        "https://example.com/start",
        "https://example.com/next",
        "http://169.254.169.254/latest/meta-data/",
        "https://example.com/final",
    ];
    let verdicts: Vec<FetchVerdict> = chain.iter().map(|u| fetch_verdict(u)).collect();
    assert_eq!(
        verdicts,
        vec![
            FetchVerdict::Allow,
            FetchVerdict::Allow,
            FetchVerdict::Block,
            FetchVerdict::Allow
        ]
    );
}

#[test]
fn fetch_verdict_with_allow_private_only_for_test_seam() {
    assert_eq!(
        fetch_verdict_with("http://127.0.0.1:2379/", true),
        FetchVerdict::Allow
    );
    assert_eq!(
        fetch_verdict_with("http://127.0.0.1:2379/", false),
        FetchVerdict::Block
    );
    // Even the test seam keeps the http/https scheme policy.
    assert_eq!(
        fetch_verdict_with("data:text/html,x", true),
        FetchVerdict::Block
    );
}

#[test]
fn irreversible_labels_match_spec_patterns_case_insensitively() {
    for label in [
        "Submit",
        "SUBMIT ORDER",
        "Pay now",
        "Payment",
        "Delete account",
        "Send message",
        "Senden",
        "Publish",
        "Grant access",
        "  pay  ",
    ] {
        assert!(is_irreversible_label(label), "{label:?}");
        assert_eq!(
            gate_click(label),
            ActionGate::NeedsConfirmation,
            "{label:?}"
        );
    }
}

#[test]
fn benign_labels_execute_the_gate() {
    for label in ["Next", "Sign in", "Learn more", "Close", "", "Continue"] {
        assert!(!is_irreversible_label(label), "{label:?}");
        assert_eq!(gate_click(label), ActionGate::Execute, "{label:?}");
    }
}

#[test]
fn batch_halt_marks_later_actions_not_executed() {
    let actions = [
        serde_json::json!({"type": "click", "target": 1}),
        serde_json::json!({"type": "wait", "ms": 100}),
        serde_json::json!({"type": "get_state"}),
    ];
    let entries = not_executed_entries(&actions[1..]);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["type"], "wait");
    assert_eq!(entries[0]["status"], "not_executed");
    assert_eq!(entries[1]["type"], "get_state");
    assert_eq!(entries[1]["status"], "not_executed");
    assert!(not_executed_entries(&[]).is_empty());
}

#[test]
fn strip_control_chars_drops_controls_but_keeps_layout() {
    let raw = "a\0b\u{7}c\u{1b}[31mred\u{7f}d\ne\tf";
    assert_eq!(strip_control_chars(raw), "abc[31mredd\ne\tf");
    assert_eq!(strip_control_chars("clean text"), "clean text");
}

#[test]
fn box_from_content_quad_computes_xywh() {
    assert_eq!(
        box_from_content_quad(&[10.0, 20.0, 110.0, 20.0, 110.0, 80.0, 10.0, 80.0]),
        Some([10.0, 20.0, 100.0, 60.0])
    );
    // Skewed quad: min/max across all four corners.
    assert_eq!(
        box_from_content_quad(&[5.0, 9.0, 15.0, 3.0, 16.0, 13.0, 6.0, 14.0]),
        Some([5.0, 3.0, 11.0, 11.0])
    );
    assert_eq!(box_from_content_quad(&[1.0, 2.0]), None);
    assert_eq!(box_from_content_quad(&[]), None);
    assert_eq!(
        box_from_content_quad(&[0.0, f64::NAN, 1.0, 1.0, 1.0, 1.0, 0.0, 1.0]),
        None
    );
}
