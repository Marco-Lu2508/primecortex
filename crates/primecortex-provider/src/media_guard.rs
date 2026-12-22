//! Inline media size guard.
//!
//! Oversized inline media is replaced by an explicit text notice instead of
//! letting the provider answer HTTP 413 and forcing a session reset. This module
//! only sees `(mime_type, data_base64)` pairs and is independent of message types.

/// Default limit for a single inline media part (decoded bytes).
pub const DEFAULT_MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;

/// Default limit for all inline media parts of one request (decoded bytes).
pub const DEFAULT_MAX_TOTAL_MEDIA_BYTES: usize = 16 * 1024 * 1024;

/// Decision for one inline media part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaGuardOutcome {
    /// The part fits and can be sent unchanged.
    Keep,
    /// The part must be replaced by a text notice.
    OmittedOversized {
        original_bytes: usize,
        /// The limit that was hit: per-part or total budget.
        limit_bytes: usize,
        mime_type: String,
    },
}

impl MediaGuardOutcome {
    /// Text to send in place of an omitted part, or `None` if it is kept.
    pub fn notice(&self) -> Option<String> {
        match self {
            Self::Keep => None,
            Self::OmittedOversized {
                original_bytes,
                limit_bytes,
                mime_type,
            } => Some(format!(
                "[Media omitted: {mime_type}, {original_bytes} bytes; \
                 sending it would exceed the inline media limit of {limit_bytes} bytes]"
            )),
        }
    }
}

/// Decoded size of a base64 payload, ignoring ASCII whitespace and padding.
pub fn estimate_base64_decoded_bytes(b64: &str) -> usize {
    let symbols = b64
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .count();
    // Split into full quads and remainder so the multiplication cannot overflow.
    (symbols / 4) * 3 + (symbols % 4) * 3 / 4
}

/// Checks a single media part against the per-part limit.
pub fn guard_inline_media_part(
    mime_type: &str,
    data_base64: &str,
    max_image_bytes: usize,
) -> MediaGuardOutcome {
    check_size(
        mime_type,
        estimate_base64_decoded_bytes(data_base64),
        max_image_bytes,
    )
}

fn check_size(mime_type: &str, original_bytes: usize, limit_bytes: usize) -> MediaGuardOutcome {
    if original_bytes <= limit_bytes {
        MediaGuardOutcome::Keep
    } else {
        omitted(mime_type, original_bytes, limit_bytes)
    }
}

fn omitted(mime_type: &str, original_bytes: usize, limit_bytes: usize) -> MediaGuardOutcome {
    MediaGuardOutcome::OmittedOversized {
        original_bytes,
        limit_bytes,
        mime_type: mime_type.to_string(),
    }
}

/// Tracks per-part and cumulative media limits across one request.
///
/// Parts are admitted in call order; to favour recent media, check the newest
/// messages first.
#[derive(Debug, Clone)]
pub struct MediaBudget {
    max_image_bytes: usize,
    max_total_bytes: usize,
    used_bytes: usize,
    omitted_count: usize,
}

impl Default for MediaBudget {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_IMAGE_BYTES, DEFAULT_MAX_TOTAL_MEDIA_BYTES)
    }
}

impl MediaBudget {
    pub fn new(max_image_bytes: usize, max_total_bytes: usize) -> Self {
        Self {
            max_image_bytes,
            max_total_bytes,
            used_bytes: 0,
            omitted_count: 0,
        }
    }

    /// Checks one part. Only kept parts consume the total budget.
    pub fn check(&mut self, mime_type: &str, data_base64: &str) -> MediaGuardOutcome {
        let size = estimate_base64_decoded_bytes(data_base64);
        let total = self.used_bytes.saturating_add(size);

        let outcome = match check_size(mime_type, size, self.max_image_bytes) {
            MediaGuardOutcome::Keep if total > self.max_total_bytes => {
                omitted(mime_type, size, self.max_total_bytes)
            }
            other => other,
        };

        if outcome == MediaGuardOutcome::Keep {
            self.used_bytes = total;
        } else {
            self.omitted_count += 1;
        }
        outcome
    }

    /// Decoded bytes of all parts kept so far.
    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    /// Number of parts omitted so far.
    pub fn omitted_count(&self) -> usize {
        self.omitted_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Base64 payload that decodes to `quads * 3` bytes.
    fn payload(quads: usize) -> String {
        "AAAA".repeat(quads)
    }

    #[test]
    fn estimates_exact_decoded_size() {
        assert_eq!(estimate_base64_decoded_bytes(""), 0);
        assert_eq!(estimate_base64_decoded_bytes("TWFu"), 3);
        assert_eq!(estimate_base64_decoded_bytes("TWE="), 2);
        assert_eq!(estimate_base64_decoded_bytes("TQ=="), 1);
        assert_eq!(estimate_base64_decoded_bytes("TQ"), 1);
    }

    #[test]
    fn estimate_ignores_whitespace() {
        assert_eq!(estimate_base64_decoded_bytes(" TW\r\nFu\tTQ==\n"), 4);
    }

    #[test]
    fn part_at_limit_is_kept() {
        assert_eq!(
            guard_inline_media_part("image/png", &payload(4), 12),
            MediaGuardOutcome::Keep
        );
    }

    #[test]
    fn part_over_limit_is_omitted() {
        assert_eq!(
            guard_inline_media_part("image/png", &payload(4), 11),
            MediaGuardOutcome::OmittedOversized {
                original_bytes: 12,
                limit_bytes: 11,
                mime_type: "image/png".to_string(),
            }
        );
    }

    #[test]
    fn notice_only_for_omitted_parts() {
        assert_eq!(MediaGuardOutcome::Keep.notice(), None);
        let notice = guard_inline_media_part("image/jpeg", &payload(4), 5)
            .notice()
            .unwrap();
        assert!(notice.contains("image/jpeg"));
        assert!(notice.contains("12 bytes"));
        assert!(notice.contains("5 bytes"));
    }

    #[test]
    fn budget_enforces_total_limit() {
        let mut budget = MediaBudget::new(12, 20);
        assert_eq!(
            budget.check("image/png", &payload(4)),
            MediaGuardOutcome::Keep
        );
        assert_eq!(
            budget.check("image/png", &payload(4)),
            MediaGuardOutcome::OmittedOversized {
                original_bytes: 12,
                limit_bytes: 20,
                mime_type: "image/png".to_string(),
            }
        );
        // A smaller part still fits because omitted parts use no budget.
        assert_eq!(
            budget.check("image/png", &payload(2)),
            MediaGuardOutcome::Keep
        );
        assert_eq!(budget.used_bytes(), 18);
        assert_eq!(budget.omitted_count(), 1);
    }

    #[test]
    fn budget_enforces_per_part_limit_first() {
        let mut budget = MediaBudget::new(6, 100);
        assert_eq!(
            budget.check("image/webp", &payload(3)),
            MediaGuardOutcome::OmittedOversized {
                original_bytes: 9,
                limit_bytes: 6,
                mime_type: "image/webp".to_string(),
            }
        );
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn default_budget_keeps_small_media() {
        let mut budget = MediaBudget::default();
        assert_eq!(budget.check("image/png", "TWFu"), MediaGuardOutcome::Keep);
        assert_eq!(budget.used_bytes(), 3);
        assert_eq!(budget.omitted_count(), 0);
    }
}
