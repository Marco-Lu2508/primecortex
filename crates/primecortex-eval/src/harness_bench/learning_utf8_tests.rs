use super::*;
use crate::harness_bench::schema::BenchRow;

#[test]
fn note_field_survives_multibyte_text() {
    let mut r: BenchRow = serde_json::from_value(serde_json::json!({})).expect("row defaults");
    r.note = Some("ä♣ family=ä♣😀; instance=x".to_owned());
    assert_eq!(note_field(&r, "family=").as_deref(), Some("ä♣😀"));
    assert_eq!(note_field(&r, "instance=").as_deref(), Some("x"));
}
