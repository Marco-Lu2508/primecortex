use super::*;

#[test]
fn multibyte_around_template_spans_do_not_panic() {
    let input = "ä♣😀 ${API_KEY} 中 ${MISSING:-dä🎉fault} →${UNCLOSED";
    let expanded =
        expand_env_with(input, |k| (k == "API_KEY").then(|| "tok-🔑".to_owned())).expect("expand");
    assert!(expanded.contains("🔑"), "{expanded}");
    assert!(expanded.contains("dä🎉fault"), "{expanded}");
    assert!(expanded.contains("${UNCLOSED"), "{expanded}");
}
