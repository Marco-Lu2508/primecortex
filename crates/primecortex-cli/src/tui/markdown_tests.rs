//! Headless tests for the markdown-light parser: bold/italic/code
//! spans, fenced blocks, headings, unclosed markers stay literal.

use super::markdown::{SpanStyle, parse_inline, parse_lines};

fn flat(text: &str) -> String {
    parse_inline(text)
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("")
}

#[test]
fn plain_text_is_one_plain_span() {
    let spans = parse_inline("hallo welt");
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].style, SpanStyle::PLAIN);
    assert_eq!(spans[0].text, "hallo welt");
}

#[test]
fn bold_markers_strip_and_flag() {
    let spans = parse_inline("ein **fettest** Wort");
    assert_eq!(flat("ein **fettest** Wort"), "ein fettest Wort");
    assert!(
        spans
            .iter()
            .any(|s| s.style.is_bold() && s.text == "fettest")
    );
    assert!(spans.iter().any(|s| s.style == SpanStyle::PLAIN));
}

#[test]
fn italic_and_code_flag() {
    let spans = parse_inline("kursiv *ja* und `code` hier");
    assert!(spans.iter().any(|s| s.style.is_italic() && s.text == "ja"));
    assert!(spans.iter().any(|s| s.style.is_code() && s.text == "code"));
    assert_eq!(
        flat("kursiv *ja* und `code` hier"),
        "kursiv ja und code hier"
    );
}

#[test]
fn unclosed_markers_stay_literal() {
    assert_eq!(flat("ein **offen"), "ein **offen");
    assert_eq!(flat("ein *offen"), "ein *offen");
    assert_eq!(flat("ein `offen"), "ein `offen");
}

#[test]
fn fenced_block_becomes_code_lines_without_fences() {
    let lines = parse_lines("vorher\n```rust\nlet x = 1;\n```\nnachher");
    // fence lines dropped: vorher, code, nachher
    assert_eq!(lines.len(), 3);
    assert!(lines[1][0].style.is_code());
    assert_eq!(lines[1][0].text, "let x = 1;");
    assert_eq!(lines[0][0].text, "vorher");
    assert_eq!(lines[2][0].text, "nachher");
}

#[test]
fn headings_become_bold_without_hashes() {
    let lines = parse_lines("# Titel\n## Unter\n### Klein\nnormal");
    assert_eq!(lines.len(), 4);
    assert!(lines[0][0].style.is_bold() && lines[0][0].text == "Titel");
    assert!(lines[1][0].style.is_bold() && lines[1][0].text == "Unter");
    assert!(lines[2][0].style.is_bold() && lines[2][0].text == "Klein");
    assert_eq!(lines[3][0].style, SpanStyle::PLAIN);
}

#[test]
fn empty_input_yields_one_empty_line() {
    let lines = parse_lines("");
    assert_eq!(lines.len(), 1);
    assert!(lines[0][0].text.is_empty());
}
