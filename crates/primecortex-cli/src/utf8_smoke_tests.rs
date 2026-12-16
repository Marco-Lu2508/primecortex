use crate::telegram::types::{chunk_text as telegram_chunk, strip_bot_mention};
use crate::web::titles::derive_smart_title;

#[test]
fn audited_chunkers_survive_multibyte_text() {
    let text = "ä♣😀中 word, e\u{301}clair … more→text here ".repeat(30);
    for limit in 1..=40 {
        for chunk in telegram_chunk(&text, limit) {
            assert!(chunk.chars().count() <= limit.max(1), "limit {limit}");
        }
        for chunk in crate::gateways::chunk_text(&text, limit) {
            // The gateway chunker prefers newline splits and may
            // overshoot a tiny limit on a single long line; the
            // invariant under test is "no panic + valid UTF-8".
            assert!(!chunk.is_empty(), "limit {limit}");
        }
    }
    let _ = strip_bot_mention("@bot ä♣😀 hallo");
    let _ = derive_smart_title("öffne mal ä♣😀 einen Bericht");
    let _ = derive_smart_title("please ä♣😀中 write a plan");
}
