//! Shared UTF-8 boundary helpers (T50): never slice inside a
//! multi-byte char. Pure std, MSRV-safe (no unstable
//! round-char-boundary helpers).

/// Largest char boundary of `s` that is `<= i` (clamped to `s.len()`).
#[must_use]
pub fn floor_char_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Smallest char boundary of `s` that is `>= i` (clamped to `s.len()`).
#[must_use]
pub fn ceil_char_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Prefix of `s` of at most `max_bytes` bytes, cut at a char boundary
/// (a multi-byte char straddling the limit is dropped whole).
#[must_use]
pub fn truncate_bytes(s: &str, max_bytes: usize) -> &str {
    let end = floor_char_boundary(s, max_bytes);
    // SAFETY-UTF8: `end` is a char boundary of `s` by construction.
    #[allow(clippy::string_slice)]
    {
        &s[..end]
    }
}

/// Prefix of `s` of at most `max_chars` Unicode scalar values.
#[must_use]
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    let end = s.char_indices().nth(max_chars).map_or(s.len(), |(i, _)| i);
    // SAFETY-UTF8: `end` is the start of the (n+1)-th char per
    // `char_indices` on `s` itself, or `s.len()` when `s` is shorter.
    #[allow(clippy::string_slice)]
    {
        &s[..end]
    }
}

/// Lowercase copy of `text` whose byte offsets are identical to
/// `text`: a char whose lowercase form has a different UTF-8 length
/// (e.g. `İ`, whose lowercase is two chars) is kept as is. Indices
/// found in the copy are therefore always char boundaries of the
/// original as well.
#[must_use]
pub fn offset_preserving_lowercase(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let mut lower = c.to_lowercase();
        match (lower.next(), lower.next()) {
            (Some(l), None) if l.len_utf8() == c.len_utf8() => out.push(l),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::truncate_preview;

    #[test]
    fn boundary_helpers_cover_all_widths_and_clamp() {
        // "a" 1B, "ä" 2B, "♣" 3B, "😀" 4B, "中" 3B: boundaries at 0,1,3,6,10,13.
        let s = "aä♣😀中";
        assert_eq!(floor_char_boundary(s, 0), 0);
        assert_eq!(floor_char_boundary(s, 2), 1);
        assert_eq!(floor_char_boundary(s, 4), 3);
        assert_eq!(floor_char_boundary(s, 7), 6);
        assert_eq!(floor_char_boundary(s, 100), s.len());
        assert_eq!(floor_char_boundary("", 5), 0);
        assert_eq!(ceil_char_boundary(s, 2), 3);
        assert_eq!(ceil_char_boundary(s, 5), 6);
        assert_eq!(ceil_char_boundary(s, 100), s.len());
        assert_eq!(ceil_char_boundary("", 3), 0);
    }

    #[test]
    fn truncate_helpers_never_split_a_char_at_any_limit() {
        let s = "ä♣😀中".repeat(12);
        for limit in 0..=40 {
            let by_bytes = truncate_bytes(&s, limit);
            assert!(by_bytes.len() <= limit, "bytes limit {limit}");
            assert!(s.starts_with(by_bytes));
            let by_chars = truncate_chars(&s, limit);
            assert!(by_chars.chars().count() <= limit, "chars limit {limit}");
            assert!(s.starts_with(by_chars));
        }
        assert_eq!(truncate_bytes("", 3), "");
        assert_eq!(truncate_chars("", 3), "");
        assert_eq!(truncate_bytes("ä♣", 1), "");
        assert_eq!(truncate_chars("ä♣", 1), "ä");
    }

    #[test]
    fn offset_preserving_lowercase_preserves_byte_offsets() {
        let text = "İÄ♣😀ABC";
        let lower = offset_preserving_lowercase(text);
        assert_eq!(lower.len(), text.len());
        assert_eq!(lower, "İä♣😀abc");
    }

    #[test]
    fn truncate_preview_is_panic_proof_at_every_budget() {
        let text = "ä♣😀中 word, e\u{301}clair … more→text here";
        for budget in 0..=40 {
            let out = truncate_preview(text, budget);
            assert!(out.chars().count() <= budget.max(1), "budget {budget}");
        }
    }
}
