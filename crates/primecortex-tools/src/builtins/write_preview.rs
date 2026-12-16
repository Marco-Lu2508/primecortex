//! Self-verifying write results (W5 T38): the shared
//! preview/line-count/edited-region helpers behind `fs.write`
//! and `fs.edit`, so a successful write can be verified from its
//! own result instead of a follow-up `fs.read`. Pure functions
//! over the exact bytes written; binary content (invalid UTF-8
//! or a NUL byte) yields a `null` preview flagged `binary`.

/// Max chars of file-start preview carried by a write result.
pub(crate) const CONTENT_PREVIEW_MAX_CHARS: usize = 240;
/// Max chars of the edited region carried by an `fs.edit` result.
pub(crate) const EDITED_REGION_MAX_CHARS: usize = 1_000;

/// Whether `bytes` must be treated as binary for preview purposes.
#[must_use]
pub(crate) fn is_binary_content(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

/// First ≤ [`CONTENT_PREVIEW_MAX_CHARS`] chars of the content
/// (char-boundary safe), with `…` appended when cut; `None` for
/// binary content.
#[must_use]
pub(crate) fn content_preview(bytes: &[u8]) -> Option<String> {
    if is_binary_content(bytes) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut preview: String = text.chars().take(CONTENT_PREVIEW_MAX_CHARS).collect();
    if text.chars().count() > CONTENT_PREVIEW_MAX_CHARS {
        preview.push('…');
    }
    Some(preview)
}

/// Line count of `bytes`: newline-terminated lines plus a final
/// unterminated line; empty content has zero lines.
#[must_use]
pub(crate) fn count_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    newlines + usize::from(bytes.last() != Some(&b'\n'))
}

/// The edited region of `current` vs `original`: the replaced
/// span ±1 line, bounded to [`EDITED_REGION_MAX_CHARS`] chars
/// (`…` when cut). `None` for binary content. Computed from the
/// common line prefix/suffix so single edits, batches and
/// `replace_all` all land on the first changed span.
#[must_use]
pub(crate) fn edited_region(original: &str, current: &str) -> Option<String> {
    if is_binary_content(original.as_bytes()) || is_binary_content(current.as_bytes()) {
        return None;
    }
    let before: Vec<&str> = original.lines().collect();
    let after: Vec<&str> = current.lines().collect();
    if after.is_empty() {
        return Some(String::new());
    }
    let mut first = 0usize;
    while first < before.len() && first < after.len() && before[first] == after[first] {
        first += 1;
    }
    let mut suffix = 0usize;
    while suffix < before.len().saturating_sub(first)
        && suffix < after.len().saturating_sub(first)
        && before[before.len() - 1 - suffix] == after[after.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let changed_end = after.len() - suffix;
    let (start, end) = if first >= changed_end {
        // Identical (or prefix-only) texts: show the first line.
        (0, 1.min(after.len()))
    } else {
        (first.saturating_sub(1), (changed_end + 1).min(after.len()))
    };
    let region = after[start..end].join("\n");
    if region.chars().count() > EDITED_REGION_MAX_CHARS {
        let mut bounded: String = region.chars().take(EDITED_REGION_MAX_CHARS).collect();
        bounded.push('…');
        Some(bounded)
    } else {
        Some(region)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_caps_chars_and_marks_the_cut() {
        assert_eq!(
            content_preview("héllo\n".as_bytes()).as_deref(),
            Some("héllo\n")
        );
        let long = "é".repeat(300);
        let preview = content_preview(long.as_bytes()).expect("text preview");
        assert_eq!(preview.chars().count(), CONTENT_PREVIEW_MAX_CHARS + 1);
        assert!(preview.ends_with('…'));
        assert_eq!(content_preview(b"a\xffb"), None, "invalid UTF-8 is binary");
        assert_eq!(content_preview(b"a\0b"), None, "NUL byte is binary");
        assert!(is_binary_content(b"a\0b"));
        assert!(!is_binary_content("héllo".as_bytes()));
    }

    #[test]
    fn line_counts_cover_empty_and_unterminated() {
        assert_eq!(count_lines(b""), 0);
        assert_eq!(count_lines(b"one"), 1);
        assert_eq!(count_lines(b"one\n"), 1);
        assert_eq!(count_lines(b"one\ntwo\n"), 2);
        assert_eq!(count_lines(b"one\ntwo"), 2);
        assert_eq!(count_lines(b"\n"), 1);
    }

    #[test]
    fn edited_region_is_the_span_plus_one_line() {
        let region = edited_region("a\nb\nc\nd\n", "a\nB\nc\nd\n").expect("region");
        assert_eq!(region, "a\nB\nc");
        let region = edited_region("a\nb\nc\nd\ne\n", "a\nb\nC1\nC2\ne\n").expect("region");
        assert_eq!(region, "b\nC1\nC2\ne");
        assert_eq!(edited_region("a\0b\n", "a\0c\n"), None);
    }

    #[test]
    fn edited_region_is_bounded() {
        let original = (0..50)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let current = (0..50)
            .map(|_| "x".repeat(60))
            .collect::<Vec<_>>()
            .join("\n");
        let region = edited_region(&original, &current).expect("region");
        assert_eq!(region.chars().count(), EDITED_REGION_MAX_CHARS + 1);
        assert!(region.ends_with('…'));
    }
}
