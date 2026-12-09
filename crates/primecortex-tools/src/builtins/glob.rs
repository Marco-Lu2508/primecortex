//! Minimal glob matcher for `.gitignore` patterns: `*`/`?` within a
//! path segment, `**` across segments.

/// Minimal glob matcher: `*` within a segment, `**` across segments
/// (only meaningful when `double_star` is set, i.e. anchored patterns).
pub(crate) fn glob_match(pattern: &str, text: &str, double_star: bool) -> bool {
    // Fast path: plain substring equality after wildcard-free compare.
    let pat_segments: Vec<&str> = pattern.split('/').collect();
    let text_segments: Vec<&str> = text.split('/').collect();
    fn segment_match(pat: &str, text: &str) -> bool {
        // Iterative `*` matcher for one path segment.
        let p: Vec<char> = pat.chars().collect();
        let t: Vec<char> = text.chars().collect();
        let (mut pi, mut ti) = (0usize, 0usize);
        let (mut star, mut retry) = (usize::MAX, 0usize);
        while ti < t.len() {
            if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
                pi += 1;
                ti += 1;
            } else if pi < p.len() && p[pi] == '*' {
                star = pi;
                retry = ti;
                pi += 1;
            } else if star != usize::MAX {
                pi = star + 1;
                retry += 1;
                ti = retry;
            } else {
                return false;
            }
        }
        while pi < p.len() && p[pi] == '*' {
            pi += 1;
        }
        pi == p.len()
    }
    fn rec(pat: &[&str], text: &[&str], double_star: bool) -> bool {
        if pat.is_empty() {
            return text.is_empty();
        }
        if double_star && pat[0] == "**" {
            if rec(&pat[1..], text, double_star) {
                return true;
            }
            return !text.is_empty() && rec(pat, &text[1..], double_star);
        }
        if text.is_empty() {
            return false;
        }
        segment_match(pat[0], text[0]) && rec(&pat[1..], &text[1..], double_star)
    }
    rec(&pat_segments, &text_segments, double_star)
}
