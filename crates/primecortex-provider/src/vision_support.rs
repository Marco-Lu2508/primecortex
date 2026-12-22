//! Fallback for models that cannot see images.
//!
//! Catalogs do not know every model, so the provider's answer decides:
//! when it refuses the images, the request is repeated without them.

use primecortex_types::{ContentPart, Message, PrimeCortexError};

const NOTE: &str = "[An image was here, but this model cannot see images. Work with text instead: \
    for web pages use the page snapshot, for files read their content. Say so if the task cannot \
    be done without seeing.]";

/// Whether the provider refused a request because of its images.
#[must_use]
pub fn is_image_refusal(err: &PrimeCortexError) -> bool {
    let (status, message) = match err {
        PrimeCortexError::ProviderDetailed { status, message } => (*status, message),
        PrimeCortexError::Provider(message) => (None, message),
        _ => return false,
    };
    if status.is_some_and(|s| ![400, 404, 415, 422, 500].contains(&s)) {
        return false;
    }
    let m = message.to_ascii_lowercase();
    let about_images = ["image", "vision", "multimodal", "multi-modal"]
        .iter()
        .any(|w| m.contains(w));
    let refused = [
        "support",
        "not allowed",
        "not a multimodal",
        "unknown variant",
        "invalid content type",
        "only text",
        "text-only",
        "must be a string",
        "cannot read",
        "does not accept",
        "not enabled",
    ]
    .iter()
    .any(|w| m.contains(w));
    // A broken or too large picture is a different problem.
    let bad_picture = [
        "too large",
        "exceeds",
        "could not process",
        "corrupt",
        "decode",
    ]
    .iter()
    .any(|w| m.contains(w));
    about_images && refused && !bad_picture
}

/// Replace every image by a note. Returns whether there were any.
pub fn without_images(messages: &mut [Message]) -> bool {
    let mut found = false;
    for part in messages.iter_mut().flat_map(|m| &mut m.content) {
        if matches!(part, ContentPart::Media { mime_type, .. } if mime_type.starts_with("image/")) {
            *part = ContentPart::Text { text: NOTE.into() };
            found = true;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detailed(status: u16, message: &str) -> PrimeCortexError {
        PrimeCortexError::ProviderDetailed {
            status: Some(status),
            message: message.into(),
        }
    }

    #[test]
    fn refusals_are_told_apart_from_other_errors() {
        for (status, message) in [
            (404, "No endpoints found that support image input"),
            (400, "this model does not support images"),
            (400, "unknown variant `image_url`, expected `text`"),
            (
                500,
                "image input is not supported - hint: you may need to provide the mmproj",
            ),
            (400, "deepseek-x is not a multimodal model"),
            (400, "Vision is not enabled for this model"),
        ] {
            assert!(is_image_refusal(&detailed(status, message)), "{message}");
        }
        for (status, message) in [
            (
                400,
                "image exceeds 5 MB maximum, only smaller sizes are supported",
            ),
            (400, "Could not process image: unsupported data"),
            (429, "image rate limit, contact support"),
            (400, "max_tokens is not supported"),
        ] {
            assert!(!is_image_refusal(&detailed(status, message)), "{message}");
        }
    }

    #[test]
    fn images_become_a_note() {
        let mut messages = vec![Message::user_with_parts(vec![
            ContentPart::Text { text: "a".into() },
            ContentPart::Media {
                mime_type: "image/png".into(),
                data_base64: "QUJD".into(),
                filename: None,
            },
        ])];
        assert!(without_images(&mut messages));
        assert!(messages[0].plain_text().contains("cannot see images"));
        assert!(!without_images(&mut messages));
    }
}
