use super::*;

#[test]
fn render_template_survives_multibyte_text() {
    let fields = BTreeMap::from([("ä".to_owned(), "♣😀".to_owned())]);
    let out = render_template("ä {value:ä} {code} {value:missing} 中", &fields, "C♣D");
    assert!(out.contains("♣😀"), "{out}");
    assert!(out.contains("C♣D"), "{out}");
    assert!(out.contains("中"), "{out}");
}
