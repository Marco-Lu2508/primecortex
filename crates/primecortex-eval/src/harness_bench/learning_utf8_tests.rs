use super::*;
use crate::harness_bench::schema::BenchRow;

#[test]
fn note_field_survives_multibyte_text() {
    let mut r = BenchRow {
        schema_version: 1,
        run_id: "r".into(),
        bank_name: "b".into(),
        bank_version: 1,
        task_id: "t".into(),
        kind: "artifact".into(),
        harness: "h".into(),
        arm: "persist".into(),
        model: "m".into(),
        provider_slug: "s".into(),
        seed: 0,
        passed: true,
        score: 1.0,
        steps: None,
        input_tokens: None,
        output_tokens: None,
        wall_ms: 0,
        cost_usd: None,
        started_at_unix: 0,
        git_sha: "unknown".into(),
        host_cpu: "test".into(),
        note: None,
    };
    r.note = Some("ä♣ family=ä♣😀; instance=x".to_owned());
    assert_eq!(note_field(&r, "family=").as_deref(), Some("ä♣😀"));
    assert_eq!(note_field(&r, "instance=").as_deref(), Some("x"));
}
