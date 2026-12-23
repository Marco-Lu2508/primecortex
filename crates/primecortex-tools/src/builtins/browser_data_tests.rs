//! Tests for `browser_data`: permission verdicts (incl. the
//! block-beats-full-access rule), answer scoping, history bounds
//! and sign-in pause state. Pure in-memory, no clock/network use.

use super::*;

#[test]
fn defaults_ask_and_full_access_skips_but_block_stays() {
    let p = SitePermissions::default();
    assert_eq!(p.browse_for("example.com"), Perm::Ask);
    assert_eq!(p.browse_verdict("example.com", false), Verdict::Ask);
    assert_eq!(p.browse_verdict("example.com", true), Verdict::Allow);
    let mut blocked = SitePermissions::default();
    blocked.apply_answer("bad.example", "browse", "block", "decline");
    assert_eq!(blocked.browse_for("bad.example"), Perm::Block);
    assert_eq!(
        blocked.browse_verdict("bad.example", true),
        Verdict::Block,
        "a blocked site stays blocked in full access"
    );
    assert_eq!(blocked.browse_verdict("BAD.example", true), Verdict::Block);
}

#[test]
fn per_site_always_beats_default_ask_and_remove_restores() {
    let mut p = SitePermissions::default();
    p.apply_answer("good.example", "browse", "allow", "site");
    assert_eq!(p.browse_verdict("good.example", false), Verdict::Allow);
    assert_eq!(p.browse_verdict("other.example", false), Verdict::Ask);
    p.remove_site("good.example");
    assert_eq!(p.browse_verdict("good.example", false), Verdict::Ask);
}

#[test]
fn all_sites_answer_rewrites_only_the_default() {
    let mut p = SitePermissions::default();
    p.apply_answer("any.example", "download", "allow", "all");
    assert_eq!(p.download, Perm::Always);
    assert_eq!(p.browse, Perm::Ask);
    assert!(p.sites.is_empty());
}

#[test]
fn once_answer_changes_nothing_durable() {
    let mut p = SitePermissions::default();
    p.apply_answer("x.example", "browse", "allow", "once");
    assert_eq!(p, SitePermissions::default());
}

#[test]
fn slot_defaults_are_independent() {
    let mut p = SitePermissions::default();
    p.set_default("download", "always");
    p.set_default("upload", "block");
    assert_eq!(p.download_verdict("a.example", false), Verdict::Allow);
    assert_eq!(p.upload_verdict("a.example", true), Verdict::Block);
    assert_eq!(p.browse_verdict("a.example", false), Verdict::Ask);
}

#[test]
fn host_key_strips_port_and_case() {
    assert_eq!(host_key("Example.COM:8443"), "example.com");
    assert_eq!(host_key("[::1]:3000"), "::1");
    assert_eq!(host_of("https://Example.com:8080/p?q=1"), "example.com");
    assert_eq!(host_of("not a url"), "");
}

#[test]
fn history_suggest_search_delete_and_clear() {
    let mut d = BrowserData::default();
    d.record("https://example.com/a", "Alpha page");
    d.record("https://example.com/b", "Beta page");
    d.record("https://other.example/c", "Gamma");
    let hits = d.suggest("alpha", 5);
    assert_eq!(hits.len(), 1);
    assert!(hits[0].url.ends_with("/a"));
    let all = d.search_history("", 2);
    assert_eq!(all.len(), 2);
    assert!(all[0].url.ends_with("/c"), "newest first: {:?}", all[0].url);
    assert!(d.delete_entry("https://example.com/a"));
    assert!(!d.delete_entry("https://example.com/a"));
    let cleared = d.clear_history_before(0);
    assert_eq!(cleared, 2);
    assert!(d.history.is_empty());
}

#[test]
fn history_dedupes_consecutive_and_skips_blank() {
    let mut d = BrowserData::default();
    d.record("about:blank", "Blank");
    d.record("", "Empty");
    assert!(d.history.is_empty());
    d.record("https://a.example/", "A");
    d.record("https://a.example/", "A again");
    assert_eq!(d.history.len(), 1);
    assert_eq!(d.history[0].title, "A again");
}

#[test]
fn history_is_bounded() {
    let mut d = BrowserData::default();
    for i in 0..(MAX_HISTORY + 10) {
        d.record(&format!("https://example.com/{i}"), "T");
    }
    assert_eq!(d.history.len(), MAX_HISTORY);
    let bytes = serde_json::to_string(&d).expect("serialize").len();
    assert!(
        bytes <= MAX_HISTORY_BYTES,
        "store fits the byte cap: {bytes}"
    );
}

#[test]
fn signin_pause_is_per_host() {
    let mut d = BrowserData::default();
    assert!(!d.signin_paused("mail.example"));
    d.set_signin_paused("mail.example", true);
    assert!(d.signin_paused("MAIL.example"));
    assert!(!d.signin_paused("other.example"));
    d.set_signin_paused("mail.example", false);
    assert!(!d.signin_paused("mail.example"));
}

#[test]
fn store_persists_roundtrip() {
    let dir = std::env::temp_dir().join(format!("pc-browser-data-{}", uuid::Uuid::new_v4()));
    let store = BrowserDataStore::open(&dir);
    store.record_history("https://example.com/", "Example");
    store.update(|d| {
        d.permissions
            .apply_answer("example.com", "browse", "allow", "site");
        d.permissions.set_cdp("example.com", true);
        d.developer_mode = true;
    });
    let reopened = BrowserDataStore::open(&dir);
    let snap = reopened.snapshot();
    assert_eq!(snap.history.len(), 1);
    assert_eq!(snap.permissions.browse_for("example.com"), Perm::Always);
    assert!(reopened.cdp_allowed("example.com"));
    assert!(!reopened.cdp_allowed("other.example"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cdp_needs_developer_mode_and_site_approval() {
    let store = BrowserDataStore::in_memory();
    store.update(|d| d.permissions.set_cdp("dev.example", true));
    assert!(!store.cdp_allowed("dev.example"), "master switch off");
    store.update(|d| d.developer_mode = true);
    assert!(store.cdp_allowed("dev.example"));
}
