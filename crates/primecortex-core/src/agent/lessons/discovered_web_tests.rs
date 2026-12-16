//! T42 web-navigation proofs: a bench-shaped archive-shop turn
//! (index -> 'Catalogue' -> 'Archive' -> year page, then writing
//! the answer file) must teach exactly one navigation lesson on
//! the current (T38 structured digest / T40 payload) shapes:
//! `browser.open` nests `digest.links`, `browser.run` nests
//! `extraction.digest`, and digest text is markdown-structured.

use super::super::discovered_guard::guard_discovered_text;
use super::super::discovered_links::links_of;
use super::tests::{answer, call, result};
use super::*;
use primecortex_types::Message;

const INDEX: &str = "http://127.0.0.1:8123/index.html";
const CATALOGUE: &str = "http://127.0.0.1:8123/catalogue.html";
const ARCHIVE: &str = "http://127.0.0.1:8123/archive/index.html";
const YEAR: &str = "http://127.0.0.1:8123/shop-2019.html";
const FINAL: &str = "The listed price of the lamp is 4815 euros.";

fn digest(title: &str, url: &str, text: &str, links: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "title": title, "url": url, "text": text, "links": links,
        "forms": [], "frames": [], "untrusted_page_content": true })
}
fn pair(id: &str, tool: &str, args: serde_json::Value, payload: serde_json::Value) -> Vec<Message> {
    vec![call(id, tool, args), result(id, tool, payload, false)]
}
fn open_pair(id: &str, url: &str, payload: serde_json::Value) -> Vec<Message> {
    pair(
        id,
        "browser.open",
        serde_json::json!({ "url": url }),
        payload,
    )
}
fn run_open(id: &str, url: &str, page: serde_json::Value) -> Vec<Message> {
    let acts = serde_json::json!([{ "type": "open", "url": url },
        { "type": "extract", "kind": "digest" }]);
    pair(
        id,
        "browser.run",
        serde_json::json!({ "actions": acts }),
        serde_json::json!({ "session": "shared", "url": url, "ok": true,
            "actions": acts, "extraction": { "kind": "digest", "digest": page },
            "untrusted_page_content": true }),
    )
}
fn index_open(id: &str) -> Vec<Message> {
    open_pair(
        id,
        INDEX,
        serde_json::json!({ "session": "shared", "url": INDEX,
        "title": "Shop", "reused_shared": true,
        "digest": digest("Shop", INDEX, "# Shop\n- Catalogue\n- Sale",
            serde_json::json!([{ "text": "Catalogue", "href": CATALOGUE },
                { "text": "Sale", "href": "http://127.0.0.1:8123/sale.html" }])) }),
    )
}
fn year_open(id: &str) -> Vec<Message> {
    open_pair(
        id,
        YEAR,
        serde_json::json!({ "session": "shared", "url": YEAR,
        "title": "2019 prices",
        "digest": digest("2019 prices", YEAR, "# 2019 prices\n4815 euros", serde_json::json!([])) }),
    )
}
#[cfg(test)]
pub(super) const INDEX_FOR_T44: &str = INDEX;

#[cfg(test)]
pub(super) fn archive_history_for_t44() -> Vec<Message> {
    archive_history()
}

fn archive_history() -> Vec<Message> {
    let cat_page = serde_json::json!({ "title": "Catalogue", "url": CATALOGUE,
        "text": "# Catalogue\n- Archive", "links": [{ "text": "Archive", "href": ARCHIVE }] });
    let arch_page = serde_json::json!({ "title": "Archive", "url": ARCHIVE,
        "text": "# Archive\n- 2019\n- 2020", "links": [{ "text": "2019", "href": YEAR },
            { "text": "2020", "href": "http://127.0.0.1:8123/shop-2020.html" }] });
    let mut h = vec![Message::user(format!(
        "What is the listed price of the lamp? {INDEX}"
    ))];
    h.extend(index_open("c1"));
    h.extend(run_open("c2", CATALOGUE, cat_page));
    h.extend(run_open("c3", ARCHIVE, arch_page));
    h.extend(year_open("c4"));
    h.extend(tail(5));
    h.push(answer(FINAL));
    h
}
fn tail(n: usize) -> Vec<Message> {
    // Snapshot + find on the year page, then write/read the answer
    // file (T38 self-verifying write payload shape).
    let mut out = pair(
        &format!("c{n}"),
        "browser.snapshot",
        serde_json::json!({}),
        serde_json::json!({ "url": YEAR, "title": "2019 prices", "refs": [],
            "text": "# 2019 prices\nThe listed price is 4815 euros." }),
    );
    out.extend(pair(&format!("c{}", n + 1), "browser.find", serde_json::json!({ "query": "lamp" }),
        serde_json::json!({ "query": "lamp", "start_url": YEAR, "visited": 1,
            "matches": [{ "url": YEAR, "title": "2019 prices", "snippet": "lamp 4815", "depth": 0, "path": [YEAR] }] })));
    out.extend(pair(&format!("c{}", n + 2), "fs.write",
        serde_json::json!({ "path": "answer.txt", "content": "4815" }),
        serde_json::json!({ "path": "answer.txt", "bytes": 4, "preview": "4815", "verified": true })));
    out.extend(pair(
        &format!("c{}", n + 3),
        "fs.read",
        serde_json::json!({ "path": "answer.txt" }),
        serde_json::json!({ "path": "answer.txt", "content": "4815" }),
    ));
    out
}
#[test]
fn archive_turn_open_by_url_writes_one_navigation_lesson() {
    let history = archive_history();
    let facts = detect_discovered(&history, "/tmp/ws");
    let explore: Vec<_> = facts
        .iter()
        .filter(|f| f.kind == DiscoveredKind::Exploration)
        .collect();
    assert_eq!(explore.len(), 1, "exactly one navigation fact: {facts:?}");
    let text = template_lesson(explore[0]);
    let guarded = guard_discovered_text(&text, FINAL, "/tmp/ws")
        .unwrap_or_else(|| panic!("navigation lesson must survive guard: {text}"));
    assert!(
        guarded.contains("'Catalogue'") && guarded.contains("'Archive'"),
        "link texts named: {guarded}"
    );
    let cat = guarded.find("Catalogue").unwrap_or(usize::MAX);
    let arc = guarded.find("Archive").unwrap_or(usize::MAX);
    assert!(cat < arc, "Catalogue before Archive: {guarded}");
    assert!(
        guarded.contains("shop-2019.html"),
        "path pattern kept: {guarded}"
    );
    assert!(!guarded.contains("4815"), "no answer value: {guarded}");
}

#[test]
fn archive_turn_multi_follow_in_one_run_names_both_links() {
    let mut h = vec![Message::user(format!(
        "What is the listed price of the lamp? {INDEX}"
    ))];
    h.extend(index_open("c1"));
    let acts = serde_json::json!([{ "type": "follow_link", "text": "Catalogue" },
        { "type": "follow_link", "text": "Archive" }, { "type": "extract", "kind": "digest" }]);
    let log = serde_json::json!([{ "type": "follow_link", "label": "Catalogue", "url": CATALOGUE },
        { "type": "follow_link", "label": "Archive", "url": ARCHIVE }]);
    let arch_page = serde_json::json!({ "title": "Archive", "url": ARCHIVE,
        "text": "# Archive\n- 2019", "links": [{ "text": "2019", "href": YEAR }] });
    h.extend(pair(
        "c2",
        "browser.run",
        serde_json::json!({ "actions": acts }),
        serde_json::json!({ "session": "shared", "url": ARCHIVE, "ok": true,
            "actions": log, "extraction": { "kind": "digest", "digest": arch_page } }),
    ));
    h.extend(year_open("c3"));
    h.extend(tail(4));
    h.push(answer(FINAL));
    let facts = detect_discovered(&h, "/tmp/ws");
    let explore = facts
        .iter()
        .find(|f| f.kind == DiscoveredKind::Exploration)
        .unwrap_or_else(|| panic!("multi-follow run must yield a lesson: {facts:?}"));
    let text = template_lesson(explore);
    assert!(
        text.contains("'Catalogue'") && text.contains("'Archive'"),
        "both follows named: {text}"
    );
    assert!(text.contains("shop-2019.html"), "final pattern: {text}");
}

#[test]
fn structured_digest_lines_yield_clean_link_texts() {
    let content = serde_json::json!({ "url": INDEX,
        "text": "# Shop\n- [Catalogue](http://127.0.0.1:8123/catalogue.html)\n\
                   [button: Archive]\n- Sale items\n> New in\n| 2019 | 2020 |\n\
                   Plain paragraph mentioned here",
        "digest": digest("Shop", INDEX, "# Shop\n- Catalogue",
            serde_json::json!([{ "text": "Catalogue", "href": CATALOGUE }])) });
    let links = links_of(&content);
    let has = |text: &str, href: &str| links.iter().any(|(t, h)| t == text && h == href);
    assert!(has("Catalogue", CATALOGUE), "markdown link kept: {links:?}");
    assert!(has("Archive", ""), "button label cleaned: {links:?}");
    assert!(has("Sale items", ""), "list item cleaned: {links:?}");
    assert!(has("Shop", ""), "heading marker stripped: {links:?}");
    assert!(
        links
            .iter()
            .all(|(t, _)| !t.starts_with(['#', '-', '>', '[', '|'])
                && !t.contains("Plain paragraph")),
        "no raw markers or paragraphs: {links:?}"
    );
    assert_eq!(
        links.iter().filter(|(t, _)| t == "Catalogue").count(),
        1,
        "href entry wins over text-only duplicate: {links:?}"
    );
}

#[test]
fn snapshot_only_navigation_resolves_link_texts_from_structured_text() {
    let snap = |id: &str, url: &str, title: &str, text: &str| {
        pair(
            id,
            "browser.snapshot",
            serde_json::json!({}),
            serde_json::json!({ "url": url, "title": title, "text": text }),
        )
    };
    let mut h = vec![Message::user(format!("find the lamp price {INDEX}"))];
    h.extend(snap("c1", INDEX, "Shop", "# Shop\n- Catalogue\n- Sale"));
    h.extend(open_pair(
        "c2",
        CATALOGUE,
        serde_json::json!({ "url": CATALOGUE, "title": "Catalogue" }),
    ));
    h.extend(snap("c3", CATALOGUE, "Catalogue", "# Catalogue\n- Archive"));
    h.extend(open_pair(
        "c4",
        ARCHIVE,
        serde_json::json!({ "url": ARCHIVE, "title": "Archive" }),
    ));
    h.extend(snap("c5", ARCHIVE, "Archive", "# Archive\n- 2019"));
    h.extend(year_open("c6"));
    h.extend(tail(7));
    h.push(answer(FINAL));
    let facts = detect_discovered(&h, "/tmp/ws");
    let explore = facts
        .iter()
        .find(|f| f.kind == DiscoveredKind::Exploration)
        .unwrap_or_else(|| panic!("structured-text navigation must teach: {facts:?}"));
    let text = template_lesson(explore);
    assert!(
        text.contains("'Catalogue'") && text.contains("'Archive'"),
        "link texts from structured text: {text}"
    );
    assert!(text.contains("shop-2019.html"), "path pattern: {text}");
}

#[test]
fn browser_visits_without_named_links_stay_refused() {
    // T37 output-only rule, browser edition: repeated visits to
    // one page (no named link led anywhere) plus writing the
    // answer file is not navigation structure.
    let mut h = vec![Message::user(format!("check the price {INDEX}"))];
    for i in 0..6 {
        h.extend(open_pair(
            &format!("c{i}"),
            YEAR,
            serde_json::json!({ "url": YEAR,
            "title": "2019 prices",
            "digest": digest("2019 prices", YEAR, "# 2019 prices\n4815", serde_json::json!([])) }),
        ));
    }
    h.extend(pair(
        "w1",
        "fs.write",
        serde_json::json!({ "path": "answer.txt", "content": "4815" }),
        serde_json::json!({ "path": "answer.txt", "bytes": 4 }),
    ));
    h.push(answer(FINAL));
    let facts = detect_discovered(&h, "/tmp/ws");
    assert!(
        facts.iter().all(|f| f.kind != DiscoveredKind::Exploration),
        "unnamed repeated visits teach nothing: {facts:?}"
    );
}

#[tokio::test]
async fn archive_turn_writes_exactly_one_lesson_to_store() {
    let full = archive_history();
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    let structure = TurnStructure::at_turn_start("/tmp/ws", &format!("look {INDEX}"));
    let signal = crate::reflect::TurnSignal {
        finished_cleanly: true,
        ..Default::default()
    };
    let written = write_discovered_lessons(
        Some(&store),
        crate::agent::LessonStoreMode::ReadWrite,
        None,
        "t42-session",
        "/tmp/ws",
        &structure,
        &full,
        &signal,
    )
    .await;
    assert_eq!(written, 1, "exactly one lesson written");
    let lessons = store.lock().expect("lock").all_lessons().expect("lessons");
    assert_eq!(lessons.len(), 1, "store holds one lesson: {lessons:?}");
    // T44: the stored text is the STRUCTURED rendering with the
    // instance year generalised into a role slot — "shop-2019.html"
    // never reaches the store, and no answer value leaks.
    assert!(
        lessons[0].text.contains("'Catalogue'")
            && lessons[0].text.contains("'Archive'")
            && lessons[0].text.contains("shop-<year from the task>.html")
            && !lessons[0].text.contains("4815")
            && !lessons[0].text.contains("shop-2019.html"),
        "stored lesson: {}",
        lessons[0].text
    );
    assert!(
        lessons[0]
            .structure
            .situation
            .contains("exploring this site"),
        "structure situation: {:?}",
        lessons[0].structure
    );
    assert!(
        lessons[0].structure.evidence.is_some(),
        "evidence pointer recorded: {:?}",
        lessons[0].structure
    );
}
