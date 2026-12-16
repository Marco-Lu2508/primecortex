use crate::builtins::browser_session::shape::frame_path_of;
use crate::builtins::shape_tool_output;
use crate::builtins::shell_verify::filtered_cargo_test_command;
use crate::builtins::web_html::{html_to_markdown, html_to_text};
use crate::mcp_bridge::config::expand_dollar_refs;

#[test]
fn audited_scanners_survive_multibyte_text() {
    let page = "<html><head><title>Ä♣😀 Test</title></head><body>\
        <h1>Übel ♣</h1><p>Text mit ä♣😀中 → … &amp; &#65;</p>\
        <script>var x = \"♣\";</script></body></html>";
    let _ = html_to_text(page);
    let _ = html_to_markdown(page);
    let _ = frame_path_of("https://ä♣.example/♣/中?x=1");
    for budget in 0..=40 {
        let input = format!("{} ä♣😀中", "w".repeat(budget));
        let (shaped, _) = shape_tool_output(&input);
        assert!(std::str::from_utf8(shaped.as_bytes()).is_ok());
    }
    let big = "ä♣😀中 error: boom\n".repeat(600);
    let (shaped, cut) = shape_tool_output(&big);
    // The cap is 4000+4000 chars; 600 repeats are 600*17 chars.
    // `cut` is true only when the input exceeds the cap.
    assert!(cut, "chars={}", big.chars().count());
    assert!(
        shaped.chars().count() <= crate::builtins::SHAPED_OUTPUT_MAX_CHARS,
        "{}",
        shaped.chars().count()
    );
    let _ = filtered_cargo_test_command("cargo test -pä", false);
    let _ = filtered_cargo_test_command("cargo test -p ä♣", false);
    let _ = expand_dollar_refs("ä♣ ${PCX_NOPE:-dä} $PCX_NOPE2 →…");
}

/// Regression tests for the T50 panic fixes (each was red on
/// 3264747 with a char-boundary panic; see commit body).
#[test]
fn find_snippet_end_inside_multibyte_does_not_panic() {
    use crate::builtins::browser_session::find_util::make_snippet;
    for pad in 0..6 {
        let t = format!("{} needle {}", "x".repeat(pad), "♣".repeat(60));
        assert!(make_snippet(&t, "needle").is_some(), "pad {pad}");
    }
    let emoji = format!("needle {}", "😀".repeat(60));
    assert!(make_snippet(&emoji, "needle").is_some());
}
