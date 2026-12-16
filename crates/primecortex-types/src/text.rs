//! Small shared text helpers.

/// Truncate `text` to at most `max_chars` characters (counted as Unicode
/// scalar values, never bytes), preferring a word boundary.
///
/// * Text that already fits is returned unchanged (no ellipsis).
/// * When cutting, the last whitespace inside the final 20% of the
///   character window is preferred; failing that, the text is cut at
///   the window edge.
/// * Trailing whitespace/punctuation is trimmed and a single `…` is
///   appended, so the result never exceeds `max_chars` chars.
/// * A cut that would split a combining-character sequence (or leave
///   a dangling ZWJ / variation selector / skin-tone modifier) drops
///   the whole trailing cluster instead.
/// * `max_chars == 0` yields `""`; `max_chars == 1` yields `"…"` for
///   any text longer than one char.
pub fn truncate_preview(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    // Reserve one char for the ellipsis.
    let budget = max_chars - 1;
    let window_start = budget.saturating_sub(budget / 5);
    let mut cut = (window_start..budget)
        .rev()
        .find(|&i| chars[i].is_whitespace())
        .filter(|&i| i > 0)
        .unwrap_or(budget);
    // If the first excluded char continues the last included grapheme
    // cluster (combining mark, ZWJ join, variation selector, skin
    // tone), drop that whole cluster rather than orphaning a base char.
    if cut < chars.len() && cut > 0 && cluster_continues(chars[cut]) {
        while cut > 0 {
            cut -= 1;
            if !cluster_continues(chars[cut]) {
                break;
            }
        }
    }
    while cut > 0 && is_trailing_trim(chars[cut - 1]) {
        cut -= 1;
    }
    let mut out: String = chars[..cut].iter().collect();
    out.push('…');
    out
}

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
    let end = s
        .char_indices()
        .nth(max_chars)
        .map_or(s.len(), |(i, _)| i);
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

/// Whether `c` continues the previous grapheme cluster (combining
/// marks in the common ranges, ZWJ, variation selectors, emoji
/// skin-tone modifiers). Cheap range checks only; no Unicode tables.
fn cluster_continues(c: char) -> bool {
    let u = u32::from(c);
    (0x0300..=0x036F).contains(&u)
        || (0x1AB0..=0x1AFF).contains(&u)
        || (0x1DC0..=0x1DFF).contains(&u)
        || (0x20D0..=0x20FF).contains(&u)
        || (0xFE00..=0xFE0F).contains(&u)
        || (0xFE20..=0xFE2F).contains(&u)
        || (0x1F3FB..=0x1F3FF).contains(&u)
        || u == 0x200D
        || (0xE0100..=0xE01EF).contains(&u)
}

/// Whether `c` should be trimmed from the end of a cut preview:
/// whitespace, cluster continuations, ASCII punctuation, and common
/// CJK/full-width punctuation.
fn is_trailing_trim(c: char) -> bool {
    c.is_whitespace()
        || cluster_continues(c)
        || c.is_ascii_punctuation()
        || matches!(
            c,
            '…' | '·'
                | '—'
                | '–'
                | '«'
                | '»'
                | '“'
                | '”'
                | '„'
                | '‚'
                | '‘'
                | '’'
                | '。'
                | '，'
                | '、'
                | '！'
                | '？'
                | '；'
                | '：'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorter_and_exact_length_text_unchanged() {
        assert_eq!(truncate_preview("hello", 10), "hello");
        assert_eq!(truncate_preview("hello", 5), "hello");
        assert_eq!(truncate_preview("", 5), "");
        assert_eq!(truncate_preview("héllo", 5), "héllo");
    }

    #[test]
    fn ascii_prefers_last_whitespace_in_final_fifth() {
        // budget 10, window starts at 8; the space at index 9 wins.
        let out = truncate_preview("aaaa bbbb cccc dddd", 11);
        assert_eq!(out, "aaaa bbbb…");
        assert!(out.chars().count() <= 11);
    }

    #[test]
    fn ascii_without_whitespace_cuts_at_budget() {
        let out = truncate_preview("abcdefghij", 5);
        assert_eq!(out, "abcd…");
        assert_eq!(out.chars().count(), 5);
    }

    #[test]
    fn trailing_punctuation_trimmed_before_ellipsis() {
        let out = truncate_preview("hello, world again", 8);
        assert_eq!(out, "hello…");
        assert!(!out.contains(','));
    }

    #[test]
    fn umlauts_and_emoji_at_boundary_stay_whole() {
        let text = "äöü äöü äöü äöü äöü";
        let out = truncate_preview(text, 9);
        assert!(out.chars().count() <= 9, "out={out:?}");
        assert!(out.ends_with('…'), "out={out:?}");
        assert!(text.starts_with(out.trim_end_matches('…')), "out={out:?}");

        let text = "a😀b😀c😀d😀e😀f";
        let out = truncate_preview(text, 6);
        assert_eq!(out, "a😀b😀c…");
        assert_eq!(out.chars().count(), 6);

        // Combining acute after the cut point must not orphan the base e.
        let text = "cafe\u{301} muesli and more text here";
        let out = truncate_preview(text, 5);
        assert!(!out.ends_with('\u{301}'), "out={out:?}");
        assert!(out.chars().count() <= 5, "out={out:?}");
    }

    #[test]
    fn edge_budgets() {
        assert_eq!(truncate_preview("abc", 0), "");
        assert_eq!(truncate_preview("abc", 1), "…");
        assert_eq!(truncate_preview("a", 1), "a");
    }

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
