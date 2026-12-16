//! Lightweight, zero-dependency multi-language syntax & unified-diff highlighter
//! for the PrimeCortex TUI (`rust`, `python`, `js`/`ts`, `go`, `bash`, `sql`, `json`, `toml`/`yaml`, `diff`).

use super::theme::ThemePalette;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxLang {
    Rust,
    Python,
    JsTs,
    Go,
    Shell,
    Sql,
    Json,
    Config,
    Diff,
    Generic,
}

impl SyntaxLang {
    #[must_use]
    pub fn from_fence(tag: &str) -> Self {
        match tag.trim().to_ascii_lowercase().as_str() {
            "rs" | "rust" => Self::Rust,
            "py" | "python" | "python3" => Self::Python,
            "js" | "jsx" | "ts" | "tsx" | "javascript" | "typescript" => Self::JsTs,
            "go" | "golang" => Self::Go,
            "sh" | "bash" | "zsh" | "shell" => Self::Shell,
            "sql" | "sqlite" | "postgres" | "postgresql" => Self::Sql,
            "json" | "jsonc" => Self::Json,
            "toml" | "yaml" | "yml" | "ini" => Self::Config,
            "diff" | "patch" => Self::Diff,
            _ => Self::Generic,
        }
    }

    fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &[
                "fn", "pub", "let", "mut", "const", "static", "struct", "enum", "impl", "trait",
                "type", "where", "async", "await", "match", "if", "else", "for", "while", "loop",
                "return", "use", "mod", "crate", "super", "self", "Self", "move", "ref", "in",
                "as", "break", "continue", "unsafe", "extern", "true", "false", "Some", "None",
                "Ok", "Err",
            ],
            Self::Python => &[
                "def", "class", "import", "from", "as", "return", "yield", "async", "await", "if",
                "elif", "else", "for", "while", "try", "except", "finally", "with", "pass",
                "break", "continue", "lambda", "and", "or", "not", "in", "is", "None", "True",
                "False", "raise", "assert",
            ],
            Self::JsTs => &[
                "function",
                "const",
                "let",
                "var",
                "return",
                "async",
                "await",
                "import",
                "export",
                "from",
                "default",
                "class",
                "interface",
                "type",
                "enum",
                "extends",
                "implements",
                "if",
                "else",
                "for",
                "while",
                "switch",
                "case",
                "try",
                "catch",
                "finally",
                "new",
                "throw",
                "typeof",
                "true",
                "false",
                "null",
                "undefined",
            ],
            Self::Go => &[
                "func",
                "package",
                "import",
                "type",
                "struct",
                "interface",
                "map",
                "chan",
                "go",
                "defer",
                "select",
                "case",
                "default",
                "if",
                "else",
                "for",
                "range",
                "return",
                "var",
                "const",
                "nil",
                "true",
                "false",
            ],
            Self::Shell => &[
                "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "case",
                "esac", "function", "export", "local", "set", "echo", "return", "exit", "true",
                "false",
            ],
            Self::Sql => &[
                "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE",
                "CREATE", "TABLE", "INDEX", "DROP", "ALTER", "JOIN", "LEFT", "INNER", "ON", "AND",
                "OR", "NOT", "NULL", "ORDER", "BY", "GROUP", "LIMIT", "AS", "DISTINCT", "select",
                "from", "where", "join", "order", "group", "limit",
            ],
            Self::Json => &["true", "false", "null"],
            Self::Config => &["true", "false", "null", "yes", "no"],
            Self::Diff => &[],
            Self::Generic => &[
                "fn", "pub", "let", "const", "struct", "enum", "impl", "async", "await", "if",
                "else", "for", "while", "return", "use", "def", "class", "import", "from",
                "function", "export", "true", "false", "null",
            ],
        }
    }

    fn comment_prefixes(self) -> &'static [&'static str] {
        match self {
            Self::Rust | Self::JsTs | Self::Go => &["//"],
            Self::Python | Self::Shell | Self::Config => &["#"],
            Self::Sql => &["--"],
            Self::Json | Self::Diff => &[],
            Self::Generic => &["//", "#", "--"],
        }
    }
}

/// Highlight a single line of unified diff (`+` green tint, `-` red tint, `@@` accent).
#[must_use]
pub fn highlight_diff_line(line: &str, pal: ThemePalette) -> Vec<Span<'static>> {
    let add_bg = Color::Rgb(19, 44, 30);
    let del_bg = Color::Rgb(54, 22, 26);
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git") {
        return vec![Span::styled(
            line.to_owned(),
            Style::new()
                .fg(pal.muted)
                .bg(pal.code_bg)
                .add_modifier(Modifier::BOLD),
        )];
    }
    if line.starts_with("@@") {
        return vec![Span::styled(
            line.to_owned(),
            Style::new()
                .fg(pal.accent)
                .bg(pal.code_bg)
                .add_modifier(Modifier::BOLD),
        )];
    }
    if line.starts_with('+') {
        return vec![Span::styled(
            line.to_owned(),
            Style::new().fg(pal.ok).bg(add_bg),
        )];
    }
    if line.starts_with('-') {
        return vec![Span::styled(
            line.to_owned(),
            Style::new().fg(pal.err).bg(del_bg),
        )];
    }
    vec![Span::styled(
        line.to_owned(),
        Style::new().fg(pal.brand).bg(pal.code_bg),
    )]
}

/// Highlight a single code line according to `lang` and the active [`ThemePalette`].
#[must_use]
pub fn highlight_line(code: &str, lang: SyntaxLang, pal: ThemePalette) -> Vec<Span<'static>> {
    if lang == SyntaxLang::Diff {
        return highlight_diff_line(code, pal);
    }
    let trimmed = code.trim_start();
    if lang
        .comment_prefixes()
        .iter()
        .any(|p| trimmed.starts_with(p))
    {
        return vec![Span::styled(
            code.to_owned(),
            Style::new()
                .fg(pal.muted)
                .bg(pal.code_bg)
                .add_modifier(Modifier::ITALIC),
        )];
    }
    if lang == SyntaxLang::Config
        && let Some(eq) = code.find('=').or_else(|| code.find(':'))
    {
        // SAFETY-UTF8: `eq` is the byte index of ASCII `=`/`:` in `code`.
        #[allow(clippy::string_slice)]
        let key = &code[..eq];
        // SAFETY-UTF8: `eq` is a boundary in `code` (see above).
        #[allow(clippy::string_slice)]
        let rest = &code[eq..];
        let mut out = vec![Span::styled(
            key.to_owned(),
            Style::new()
                .fg(pal.accent)
                .bg(pal.code_bg)
                .add_modifier(Modifier::BOLD),
        )];
        out.extend(tokenize_line(rest, lang, pal));
        return out;
    }
    tokenize_line(code, lang, pal)
}

fn tokenize_line(code: &str, lang: SyntaxLang, pal: ThemePalette) -> Vec<Span<'static>> {
    let keywords = lang.keywords();
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut in_str = false;
    let mut str_quote = '"';
    let mut escaped = false;
    let chars: Vec<char> = code.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if in_str {
            buf.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == str_quote {
                let s = std::mem::take(&mut buf);
                let is_json_key = lang == SyntaxLang::Json
                    && chars[i + 1..]
                        .iter()
                        .find(|c| !c.is_whitespace())
                        .is_some_and(|c| *c == ':');
                let color = if is_json_key { pal.accent } else { pal.string };
                out.push(Span::styled(s, Style::new().fg(color).bg(pal.code_bg)));
                in_str = false;
            }
            i += 1;
            continue;
        }

        // Inline comment start (`//`, `#`, `--`) outside strings.
        if (ch == '/' && chars.get(i + 1) == Some(&'/') && lang.comment_prefixes().contains(&"//"))
            || (ch == '#' && lang.comment_prefixes().contains(&"#"))
            || (ch == '-'
                && chars.get(i + 1) == Some(&'-')
                && lang.comment_prefixes().contains(&"--"))
        {
            flush_word(&mut out, &mut buf, keywords, lang, pal);
            let rest: String = chars[i..].iter().collect();
            out.push(Span::styled(
                rest,
                Style::new()
                    .fg(pal.muted)
                    .bg(pal.code_bg)
                    .add_modifier(Modifier::ITALIC),
            ));
            break;
        }

        if ch == '"' || ch == '\'' || (ch == '`' && lang == SyntaxLang::JsTs) {
            flush_word(&mut out, &mut buf, keywords, lang, pal);
            in_str = true;
            str_quote = ch;
            buf.push(ch);
        } else if ch.is_alphanumeric() || ch == '_' {
            buf.push(ch);
        } else if ch == '!' && lang == SyntaxLang::Rust && !buf.is_empty() {
            buf.push(ch);
            let mac = std::mem::take(&mut buf);
            out.push(Span::styled(
                mac,
                Style::new()
                    .fg(pal.warn)
                    .bg(pal.code_bg)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            flush_word(&mut out, &mut buf, keywords, lang, pal);
            out.push(Span::styled(
                ch.to_string(),
                Style::new().fg(pal.brand).bg(pal.code_bg),
            ));
        }
        i += 1;
    }

    if !buf.is_empty() {
        if in_str {
            out.push(Span::styled(
                buf,
                Style::new().fg(pal.string).bg(pal.code_bg),
            ));
        } else {
            flush_word(&mut out, &mut buf, keywords, lang, pal);
        }
    }
    out
}

fn flush_word(
    out: &mut Vec<Span<'static>>,
    buf: &mut String,
    keywords: &[&str],
    lang: SyntaxLang,
    pal: ThemePalette,
) {
    if buf.is_empty() {
        return;
    }
    let word = std::mem::take(buf);
    let style = if keywords.contains(&word.as_str()) {
        Style::new()
            .fg(pal.keyword)
            .bg(pal.code_bg)
            .add_modifier(Modifier::BOLD)
    } else if word.chars().all(|c| c.is_ascii_digit() || c == '_')
        || (word.starts_with("0x") && word.len() > 2)
    {
        Style::new().fg(pal.number).bg(pal.code_bg)
    } else if matches!(lang, SyntaxLang::Rust | SyntaxLang::Go | SyntaxLang::JsTs)
        && word.chars().next().is_some_and(char::is_uppercase)
    {
        Style::new().fg(pal.accent).bg(pal.code_bg)
    } else {
        Style::new().fg(pal.brand).bg(pal.code_bg)
    };
    out.push(Span::styled(word, style));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_rust_keywords_macros_strings_and_numbers() {
        let pal = ThemePalette::tokyo_night();
        let spans = highlight_line(
            "pub fn run() { println!(\"ok\", 42); }",
            SyntaxLang::Rust,
            pal,
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "pub" && s.style.fg == Some(pal.keyword))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "println!" && s.style.fg == Some(pal.warn))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "\"ok\"" && s.style.fg == Some(pal.string))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "42" && s.style.fg == Some(pal.number))
        );
    }

    #[test]
    fn highlights_unified_diff_add_del_and_hunk() {
        let pal = ThemePalette::copper_graphite();
        let add = highlight_line("+added line", SyntaxLang::Diff, pal);
        let del = highlight_line("-removed line", SyntaxLang::Diff, pal);
        let hunk = highlight_line("@@ -1,2 +1,3 @@", SyntaxLang::Diff, pal);
        assert_eq!(add[0].style.fg, Some(pal.ok));
        assert_eq!(del[0].style.fg, Some(pal.err));
        assert_eq!(hunk[0].style.fg, Some(pal.accent));
    }

    #[test]
    fn highlights_json_keys_separately_from_string_values() {
        let pal = ThemePalette::catppuccin_mocha();
        let spans = highlight_line("  \"model\": \"ember\",", SyntaxLang::Json, pal);
        assert!(
            spans
                .iter()
                .any(|s| s.content == "\"model\"" && s.style.fg == Some(pal.accent))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "\"ember\"" && s.style.fg == Some(pal.string))
        );
    }
}
