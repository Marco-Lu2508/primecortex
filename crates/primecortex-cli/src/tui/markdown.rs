//! Markdown-light parser for transcript rendering: `**bold**`,
//! `*italic*`, `` `inline code` ``, fenced ``` ```code blocks``` and
//! leading `#`/`##`/`###` headings. Pure string logic (no ratatui, no
//! external crate): [`parse_lines`] returns ratatui-free styled spans
//! (`text` + [`SpanStyle`] bits); the renderer maps the bits to styles.
//! Unclosed markers degrade to literal text — never a panic, never lost
//! content.

/// Style bits of a parsed span (rendered as a ratatui `Style` later).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpanStyle(pub u8);

impl SpanStyle {
    /// No styling.
    pub const PLAIN: Self = Self(0);
    /// Bold (`**…**` or a heading).
    pub const BOLD: Self = Self(1 << 0);
    /// Italic (`*…*`).
    pub const ITALIC: Self = Self(1 << 1);
    /// Inline or fenced code (monospace hint for the renderer).
    pub const CODE: Self = Self(1 << 2);

    /// Combine two style bitsets.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether the bold bit is set.
    #[must_use]
    pub fn is_bold(self) -> bool {
        self.0 & Self::BOLD.0 != 0
    }

    /// Whether the italic bit is set.
    #[must_use]
    pub fn is_italic(self) -> bool {
        self.0 & Self::ITALIC.0 != 0
    }

    /// Whether the code bit is set.
    #[must_use]
    pub fn is_code(self) -> bool {
        self.0 & Self::CODE.0 != 0
    }
}

/// One parsed span: literal closest text plus its style bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdSpan {
    /// Span text (markers stripped).
    pub text: String,
    /// Style bits.
    pub style: SpanStyle,
}

fn span(text: &str, style: SpanStyle) -> MdSpan {
    MdSpan {
        text: text.to_owned(),
        style,
    }
}

/// Structured display line produced by [`parse_blocks`], preserving fenced code language tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdLine {
    /// Normal inline-styled markdown text line.
    Text(Vec<MdSpan>),
    /// Heading line (`#`, `##`, `###`).
    Heading(String),
    /// One line inside a fenced code block, with the fence's language tag (may be empty).
    Code { lang: String, line: String },
}

/// Parse `text` into structured [`MdLine`]s, keeping each fenced block's language tag
/// (` ```rust `, ` ```diff `, ` ```python `, …) for syntax highlighting.
#[must_use]
pub fn parse_blocks(text: &str) -> Vec<MdLine> {
    let mut lines: Vec<MdLine> = Vec::new();
    let mut fence_lang: Option<String> = None;
    for raw in text.split('\n') {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if fence_lang.is_some() {
                fence_lang = None;
            } else {
                let lang = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                fence_lang = Some(lang);
            }
            continue;
        }
        if let Some(lang) = &fence_lang {
            lines.push(MdLine::Code {
                lang: lang.clone(),
                line: raw.to_owned(),
            });
            continue;
        }
        if let Some(heading) = heading_text(trimmed) {
            lines.push(MdLine::Heading(heading.to_owned()));
            continue;
        }
        lines.push(MdLine::Text(parse_inline(raw)));
    }
    if lines.is_empty() {
        lines.push(MdLine::Text(vec![span("", SpanStyle::PLAIN)]));
    }
    lines
}

/// Parse `text` into display lines of styled spans. Fenced code blocks
/// become `CODE` spans (fence lines dropped, language tag dropped);
/// headings become `BOLD` spans with the `#` prefix stripped.
#[must_use]
pub fn parse_lines(text: &str) -> Vec<Vec<MdSpan>> {
    let mut lines: Vec<Vec<MdSpan>> = Vec::new();
    let mut in_fence = false;
    for raw in text.split('\n') {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            lines.push(vec![span(raw, SpanStyle::CODE)]);
            continue;
        }
        if let Some(heading) = heading_text(trimmed) {
            lines.push(vec![span(heading, SpanStyle::BOLD)]);
            continue;
        }
        lines.push(parse_inline(raw));
    }
    if lines.is_empty() {
        lines.push(vec![span("", SpanStyle::PLAIN)]);
    }
    lines
}

fn heading_text(trimmed: &str) -> Option<&str> {
    for hashes in ["### ", "## ", "# "] {
        if let Some(rest) = trimmed.strip_prefix(hashes) {
            return Some(rest);
        }
    }
    None
}

/// Parse one non-fence, non-heading line: `**bold**`, `*italic*`,
/// `` `code` ``. Nesting is out of scope; unmatched markers stay
/// literal.
#[must_use]
pub fn parse_inline(line: &str) -> Vec<MdSpan> {
    let mut spans: Vec<MdSpan> = Vec::new();
    let mut rest = line;
    loop {
        // Find the earliest marker of any kind.
        let mut best: Option<(usize, &str, SpanStyle, usize)> = None; // (byte idx, marker, style, marker len)
        for (marker, style) in [
            ("**", SpanStyle::BOLD),
            ("*", SpanStyle::ITALIC),
            ("`", SpanStyle::CODE),
        ] {
            if let Some(idx) = rest.find(marker) {
                let better = best.is_none_or(|(b, _, _, _)| idx < b);
                if better {
                    best = Some((idx, marker, style, marker.len()));
                }
            }
        }
        let Some((idx, marker, style, marker_len)) = best else {
            push_text(&mut spans, rest, SpanStyle::PLAIN);
            break;
        };
        // SAFETY-UTF8: `idx` comes from `rest.find(marker)` on the same
        // string; `idx + marker_len` crosses the ASCII match.
        #[allow(clippy::string_slice)]
        let before_marker = &rest[..idx];
        push_text(&mut spans, before_marker, SpanStyle::PLAIN);
        // SAFETY-UTF8: as above.
        #[allow(clippy::string_slice)]
        let after_open = &rest[idx + marker_len..];
        match after_open.find(marker) {
            // `**` vs `*` overlap: a single-star search for italic must
            // not consume the second star of a `**` opener — the find
            // above already prefers `**` at the same index, and the
            // closer search for `*` may land on a `**` pair; acceptable
            // for markdown-light (content stays intact either way).
            Some(close) if close > 0 => {
                // SAFETY-UTF8: `close` is the byte index of the closing
                // marker in `after_open` per `find` on the same string.
                #[allow(clippy::string_slice)]
                let inner = &after_open[..close];
                push_text(&mut spans, inner, style);
                // SAFETY-UTF8: `close + marker_len` crosses that marker.
                rest = {
                    #[allow(clippy::string_slice)]
                    {
                        &after_open[close + marker_len..]
                    }
                };
            }
            _ => {
                // Unclosed marker: keep it literal and move past it.
                push_text(&mut spans, marker, SpanStyle::PLAIN);
                rest = after_open;
            }
        }
    }
    if spans.is_empty() {
        spans.push(span("", SpanStyle::PLAIN));
    }
    spans
}

fn push_text(spans: &mut Vec<MdSpan>, text: &str, style: SpanStyle) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.text.push_str(text);
        return;
    }
    spans.push(span(text, style));
}
