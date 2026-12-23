//! Unit tests for [`super::PrivateOriginAllowlist`]: parsing,
//! exact matching, env-format rejection, and the Fetch verdict
//! integration. Pure/local only — no network, no Chromium.
use super::{
    PrivateOriginAllowlist, clear_browser_private_allowlist, set_browser_private_allowlist,
};
use crate::builtins::browser_guard::{FetchVerdict, fetch_verdict_for};
use crate::builtins::web_http::parse_http_url;
use std::sync::Arc;

fn allows(list: &PrivateOriginAllowlist, url: &str) -> bool {
    list.allows_url(&parse_http_url(url).expect("test url parses"))
}

#[test]
fn parse_normalises_case_and_default_port_and_dedupes() {
    let list = PrivateOriginAllowlist::parse(
        "HTTP://LOCALHOST:80, http://127.0.0.1:8080/, http://localhost/, http://[::1]:9000",
    )
    .expect("valid origins parse");
    assert_eq!(
        list.origins(),
        vec![
            "http://localhost:80".to_owned(),
            "http://127.0.0.1:8080".to_owned(),
            "http://[::1]:9000".to_owned(),
        ],
        "case/default-port normalised, duplicate collapsed"
    );
    assert!(allows(&list, "http://localhost/some/page?x=1"));
    assert!(allows(&list, "http://127.0.0.1:8080"));
    assert!(allows(&list, "http://[::1]:9000/"));
    assert!(!allows(&list, "https://localhost/some/page"));
}

#[test]
fn parse_rejects_wildcards_paths_and_public_hosts() {
    for bad in [
        "*",
        "http://*.localhost:8080",
        "http://127.0.0.1:8080/path",
        "http://127.0.0.1:8080/p?q=1",
        "http://127.0.0.1:8080/#frag",
        "http://user@127.0.0.1:8080",
        "http://8.8.8.8:8080",
        "http://example.com:8080",
        "http://foo.localhost:8080",
        "http://dev.internal:8080",
        "ftp://127.0.0.1:21",
        "127.0.0.1:8080",
        "http://127.0.0.1:notaport",
    ] {
        let err = PrivateOriginAllowlist::parse(bad).expect_err("junk origin must be rejected");
        assert!(
            err.to_string().contains("browser allow origin"),
            "{bad:?} -> clear rejection: {err}"
        );
    }
    // Empty env-style value is the empty list, not an error.
    let empty = PrivateOriginAllowlist::parse("").expect("blank parses empty");
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
}

#[test]
fn matching_is_exact_per_host_port_and_scheme() {
    let by_ip = PrivateOriginAllowlist::from_origin("http://127.0.0.1:9123")
        .expect("loopback origin parses");
    assert!(allows(&by_ip, "http://127.0.0.1:9123/page"));
    assert!(
        !allows(&by_ip, "http://127.0.0.1:9124/page"),
        "other port blocked"
    );
    assert!(
        !allows(&by_ip, "http://localhost:9123/page"),
        "localhost != 127.0.0.1"
    );
    assert!(
        !allows(&by_ip, "https://127.0.0.1:9123/page"),
        "other scheme blocked"
    );
    assert!(
        !allows(&by_ip, "http://10.0.0.5:9123/page"),
        "other private IP blocked"
    );

    let by_name = PrivateOriginAllowlist::from_origin("http://localhost:9123")
        .expect("localhost origin parses");
    assert!(allows(&by_name, "http://localhost:9123/"));
    assert!(
        !allows(&by_name, "http://127.0.0.1:9123/"),
        "127.0.0.1 != localhost"
    );
    assert!(
        !allows(&by_name, "http://sub.localhost:9123/"),
        "subdomain not listed"
    );

    let private_range = PrivateOriginAllowlist::from_origin("http://192.168.1.50:3000")
        .expect("RFC1918 literal parses");
    assert!(allows(&private_range, "http://192.168.1.50:3000/app"));
    assert!(!allows(&private_range, "http://192.168.1.51:3000/app"));
}

#[test]
fn fetch_verdict_allows_only_the_exact_allowlisted_origin() {
    let list = PrivateOriginAllowlist::parse("http://127.0.0.1:9123,http://localhost:3000")
        .expect("list parses");
    assert_eq!(
        fetch_verdict_for("http://127.0.0.1:9123/index.html", false, &list),
        FetchVerdict::Allow
    );
    assert_eq!(
        fetch_verdict_for("http://localhost:3000/app", false, &list),
        FetchVerdict::Allow
    );
    // Redirect target on another private origin: blocked.
    assert_eq!(
        fetch_verdict_for("http://127.0.0.1:9124/redirected", false, &list),
        FetchVerdict::Block
    );
    assert_eq!(
        fetch_verdict_for("http://10.0.0.5:9123/redirected", false, &list),
        FetchVerdict::Block
    );
    assert_eq!(
        fetch_verdict_for("http://localhost:9123/not-the-name-entry", false, &list),
        FetchVerdict::Block,
        "localhost entry is for port 3000 only"
    );
    // Empty allowlist: production verdicts unchanged.
    let empty = PrivateOriginAllowlist::default();
    assert_eq!(
        fetch_verdict_for("http://127.0.0.1:9123/index.html", false, &empty),
        FetchVerdict::Block
    );
    assert_eq!(
        fetch_verdict_for("http://127.0.0.1:9123/index.html", true, &empty),
        FetchVerdict::Allow,
        "the allow_private test seam still wins"
    );
}

#[test]
fn registry_roundtrips_per_session_id() {
    let key = format!("allowlist-test-{}", std::process::id());
    let list = Arc::new(
        PrivateOriginAllowlist::from_origin("http://127.0.0.1:9123").expect("origin parses"),
    );
    set_browser_private_allowlist(&key, Arc::clone(&list));
    let found = super::browser_private_allowlist_for(&key).expect("registered");
    assert_eq!(found.origins(), list.origins());
    clear_browser_private_allowlist(&key);
    assert!(super::browser_private_allowlist_for(&key).is_none());
}

/// Full access opens the private network for that chat only, at once and
/// only as long as it lasts.
#[test]
fn full_access_opens_the_private_network_for_its_chat() {
    use crate::builtins::browser_session::allow_user_browser;
    let list = super::resolve_browser_allowlist(&["home-full"]).expect("list");
    let shared = Arc::clone(&list);
    let home = [
        "http://192.168.1.1/",
        "https://nas.local:8006/",
        "http://localhost:3000/",
        "https://apps.example.com:8443/",
    ];
    assert!(home.iter().all(|url| !allows(&shared, url)));
    allow_user_browser("home-full", true);
    for url in home {
        assert!(allows(&shared, url), "{url}");
        assert_eq!(fetch_verdict_for(url, false, &shared), FetchVerdict::Allow);
    }
    assert!(shared.may_resolve_private("apps.example.com"));
    assert_eq!(
        fetch_verdict_for("file:///etc/passwd", false, &shared),
        FetchVerdict::Block
    );
    list.act_for("home-other");
    assert!(home.iter().all(|url| !allows(&shared, url)));
    list.act_for("home-full");
    allow_user_browser("home-full", false);
    assert!(home.iter().all(|url| !allows(&shared, url)));
}

#[test]
fn names_of_the_private_network() {
    for name in ["nas", "nas.lan", "box.home.arpa", "pve.local", "localhost"] {
        assert!(super::is_private_name(name), "{name}");
    }
    for name in ["example.com", "plan.example", "homelan.example.org"] {
        assert!(!super::is_private_name(name), "{name}");
    }
}
