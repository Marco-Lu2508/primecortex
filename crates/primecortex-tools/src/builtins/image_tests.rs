use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-image-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize().expect("canonical")
}

fn ctx(dir: &std::path::Path) -> ToolContext {
    ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "image-test".into(),
    }
}

/// Minimal valid PNG header (signature + IHDR with width=3, height=2).
fn png_header() -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    v.extend_from_slice(&13u32.to_be_bytes()); // IHDR chunk length
    v.extend_from_slice(b"IHDR");
    v.extend_from_slice(&3u32.to_be_bytes()); // width
    v.extend_from_slice(&2u32.to_be_bytes()); // height
    v.extend_from_slice(&[8, 2, 0, 0, 0]); // bit depth, color type, ...
    v.extend_from_slice(&[0, 0, 0, 0]); // CRC (not validated by header parse)
    v
}

#[test]
fn base64_known_vectors() {
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_encode(b"foo"), "Zm9v");
    assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
    assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
}

#[test]
fn detect_formats_and_dimensions() {
    let info = detect_image(&png_header()).expect("png");
    assert_eq!(info.format, "png");
    assert_eq!(info.width, Some(3));
    assert_eq!(info.height, Some(2));

    // GIF89a 1x1 header.
    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&1u16.to_le_bytes());
    gif.extend_from_slice(&1u16.to_le_bytes());
    let info = detect_image(&gif).expect("gif");
    assert_eq!(
        (info.format, info.width, info.height),
        ("gif", Some(1), Some(1))
    );

    // JPEG SOI + APP0 + SOF0 (width 5, height 4).
    let mut jpg = vec![0xFF, 0xD8];
    jpg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
    jpg.extend_from_slice(&[0u8; 14]);
    jpg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 8]);
    jpg.extend_from_slice(&4u16.to_be_bytes());
    jpg.extend_from_slice(&5u16.to_be_bytes());
    jpg.extend_from_slice(&[0u8; 10]);
    let info = detect_image(&jpg).expect("jpeg");
    assert_eq!(
        (info.format, info.width, info.height),
        ("jpeg", Some(5), Some(4))
    );

    // JPEG without SOF (SOS first): format known, dimensions unknown.
    let no_sof = [0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x08];
    let info = detect_image(&no_sof).expect("jpeg nosof");
    assert_eq!(info.format, "jpeg");
    assert_eq!(info.width, None);

    // Not an image.
    assert!(detect_image(b"just some text bytes").is_none());
    assert!(detect_image(b"").is_none());
}

#[tokio::test]
async fn image_read_reports_info_and_capped_preview() {
    let dir = temp_dir("happy");
    std::fs::write(dir.join("pic.png"), png_header()).expect("fixture");
    let out = ImageReadTool
        .run(&ctx(&dir), serde_json::json!({"path": "pic.png"}))
        .await
        .expect("must succeed");
    assert!(!out.is_error);
    assert_eq!(out.content["format"], serde_json::json!("png"));
    assert_eq!(out.content["media_type"], serde_json::json!("image/png"));
    assert_eq!(out.content["width"], serde_json::json!(3));
    assert_eq!(out.content["height"], serde_json::json!(2));
    assert_eq!(out.content["preview_truncated"], serde_json::json!(false));
    let preview = out.content["preview_base64"].as_str().expect("preview");
    assert!(
        preview.starts_with("iVBORw0KGgo"),
        "png base64 prefix, got {preview}"
    );
    assert!(!ImageReadTool.definition().requires_approval);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn image_read_preview_cap_zero_and_small() {
    let dir = temp_dir("cap");
    let mut bytes = png_header();
    bytes.extend(std::iter::repeat_n(0xAB, 100));
    std::fs::write(dir.join("big.png"), bytes).expect("fixture");

    let out = ImageReadTool
        .run(
            &ctx(&dir),
            serde_json::json!({"path": "big.png", "preview_bytes": 0}),
        )
        .await
        .expect("zero preview");
    assert_eq!(out.content["preview_base64"], serde_json::json!(""));
    assert_eq!(out.content["preview_truncated"], serde_json::json!(true));

    let out = ImageReadTool
        .run(
            &ctx(&dir),
            serde_json::json!({"path": "big.png", "preview_bytes": 3}),
        )
        .await
        .expect("small preview");
    assert_eq!(out.content["preview_base64"], serde_json::json!("iVBO"));
    assert_eq!(out.content["preview_bytes_included"], serde_json::json!(3));

    // Over-cap argument clamps instead of erroring.
    let out = ImageReadTool
        .run(
            &ctx(&dir),
            serde_json::json!({"path": "big.png", "preview_bytes": 99_000_000}),
        )
        .await
        .expect("clamped preview");
    assert_eq!(out.content["preview_truncated"], serde_json::json!(false));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn image_read_rejects_non_image_and_escape_and_missing() {
    let dir = temp_dir("reject");
    std::fs::write(dir.join("notes.txt"), b"not an image at all").expect("fixture");
    let err = ImageReadTool
        .run(&ctx(&dir), serde_json::json!({"path": "notes.txt"}))
        .await
        .expect_err("non-image must fail");
    assert!(matches!(err, PrimeCortexError::Tool(_)), "got: {err:?}");
    assert!(
        format!("{err}").contains("not a recognized image"),
        "got: {err}"
    );

    let err = ImageReadTool
        .run(&ctx(&dir), serde_json::json!({"path": "../escape.png"}))
        .await
        .expect_err("escape must fail");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );

    let err = ImageReadTool
        .run(&ctx(&dir), serde_json::json!({"path": "missing.png"}))
        .await
        .expect_err("missing must fail");
    assert!(matches!(err, PrimeCortexError::NotFound(_)), "got: {err:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
