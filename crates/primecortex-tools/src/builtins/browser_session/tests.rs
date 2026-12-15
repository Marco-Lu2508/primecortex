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
    assert!(!def.mutates);
}
