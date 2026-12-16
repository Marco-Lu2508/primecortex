use crate::compaction::compact;
use crate::refine::parse_proposed_edit;
use primecortex_types::Message;

#[test]
fn audited_scanners_survive_multibyte_text() {
    let _ = parse_proposed_edit("x REFINE-EDIT: ä♣😀 END-REFINE-EDIT");
    let hist: Vec<Message> = (0..12)
        .map(|i| Message::user(format!("ä♣😀 turn {i}")))
        .collect();
    let _ = compact(hist, 4);
    for pad in 0..6 {
        let text = format!("hand {}{}", "x".repeat(pad), "♣♦♥♠".repeat(80));
        let out = crate::session_store::search::highlight_snippet(&text, &["hand".to_owned()]);
        assert!(out.starts_with("[hand]"), "{out}");
    }
}
