use crate::fingerprint::url_path_pattern;
use crate::lesson_hygiene::backticked_items;
use crate::lesson_junk::{action_is_only_retry, keys_list_is_generic_containers};
use crate::lesson_structure::parse_when_prefix;
use crate::lessons_quality::validate_lesson_text;
use crate::playbook::PlaybookEntry;

#[test]
fn audited_sites_survive_multibyte_text() {
    let _ = url_path_pattern("https://ä♣😀.example/♣/中?x=1");
    let _ = backticked_items("ä `♣😀中` über `→`");
    assert!(!keys_list_is_generic_containers(
        "ä♣ retry (keys: ä♣, actions)"
    ));
    let _ = action_is_only_retry("ä situation: try again now ♣");
    let _ = parse_when_prefix("When ä♣😀, do the thing.");
    let _ = validate_lesson_text("ä♣😀 (keys: session) retry");
    let entry = PlaybookEntry::parse("id", "ä♣😀 gelernt [helpful=1 harmful=0]", 0);
    assert_eq!(entry.helpful, 1);
    let body = PlaybookEntry::parse("id2", "中♣ body ä", 0);
    let _ = body.heading.len();
}
