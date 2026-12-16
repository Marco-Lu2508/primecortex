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

/// Regression (T50): `grep_sessions` indexed the original haystack
/// with offsets from a `to_lowercase()` copy; `K` (U+212A, 3 bytes)
/// lowercases to `k` (1 byte), shifting every later index: on
/// 3264747 this panicked with "end byte index 2 is not a char
/// boundary; it is inside 'K'".
#[test]
fn grep_snippet_with_kelvin_sign_does_not_panic() {
    use crate::grep_sessions;
    use primecortex_core::SessionStore;
    use primecortex_types::{Message, Session};
    let store = SessionStore::in_memory().expect("open store");
    let session = Session::new_draft("fake", "fake-model", "/tmp");
    let msg = Message::user("\u{212a} Wert ende");
    store.save(&session, &[msg]).expect("save");
    let hits = grep_sessions(&store, "wert").expect("grep");
    assert_eq!(hits.len(), 1, "hits: {hits:?}");
    assert!(hits[0].snippet.contains("Wert"), "{}", hits[0].snippet);
}
