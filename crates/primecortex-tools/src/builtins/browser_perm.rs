//! Asking the person about browser permissions, gating sensitive
//! actions, and the agent-facing history search (rows B4–B6, B12).
//!
//! The tools crate cannot reach the web layer's approval hub, so the
//! web layer installs a [`PermissionAsker`] here (mirroring
//! [`super::user_browser::allow_user_browser`]). Every asker call
//! carries only PC-constructed fields (host, slot, action label) —
//! never a string read out of a page — and the answer is one of the
//! fixed wire values below. A page can therefore never grant itself
//! a permission, however its text is phrased.
//!
//! With no asker installed (CLI/headless runs without the web layer),
//! `Ask` answers deny: fail closed, never silently allow.

use std::sync::{Arc, Mutex, OnceLock};

/// Wire values for an answer.
pub mod answer {
    /// Allow this once; nothing durable changes.
    pub const ONCE: &str = "once";
    /// Allow and remember for this site.
    pub const SITE: &str = "site";
    /// Allow and remember for all sites (Browse/Download/Upload).
    pub const ALL: &str = "all";
    /// Refuse; for site permissions also block this site.
    pub const DECLINE: &str = "decline";
    /// Nobody answered (no UI, or the turn was stopped): refused this
    /// time, but nothing is remembered.
    pub const UNANSWERED: &str = "unanswered";
}

/// One permission question.
#[derive(Debug, Clone, PartialEq)]
pub struct PermQuestion {
    /// Chat session the question belongs to.
    pub session_id: String,
    /// `browse` | `download` | `upload` | `cdp` | `history`.
    pub slot: String,
    /// Host the question is about ("" for history).
    pub host: String,
    /// Human-readable action summary (PC-built, page-free).
    pub label: String,
}

/// Asks one question; resolves with a wire answer (`once`, `site`,
/// `all`, `decline`).
pub type PermissionAsker = Arc<
    dyn Fn(PermQuestion) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send>>
        + Send
        + Sync,
>;

static ASKER: OnceLock<Mutex<Option<PermissionAsker>>> = OnceLock::new();

fn asker_slot() -> &'static Mutex<Option<PermissionAsker>> {
    ASKER.get_or_init(|| Mutex::new(None))
}

/// Install (or clear) the web layer's asker.
pub fn set_permission_asker(asker: Option<PermissionAsker>) {
    if let Ok(mut guard) = asker_slot().lock() {
        *guard = asker;
    }
}

/// Ask the person one permission question. No asker installed, or
/// the asker fails, answers `unanswered`, which allows nothing.
///
/// A chat with full access is never asked. Only a sign-in still waits:
/// that is the person typing, not a permission.
pub async fn ask_permission(question: PermQuestion) -> String {
    if question.slot != "signin" && super::browser_session::is_full_access(&question.session_id) {
        return answer::ONCE.to_owned();
    }
    let asker = {
        let guard = asker_slot().lock();
        guard.ok().and_then(|g| g.clone())
    };
    match asker {
        Some(ask) => {
            let out = ask(question).await;
            match out.as_str() {
                answer::ONCE | answer::SITE | answer::ALL | answer::DECLINE => out,
                _ => answer::UNANSWERED.to_owned(),
            }
        }
        None => answer::UNANSWERED.to_owned(),
    }
}

/// Answers the questions of one test; tests take turns, as the asker is
/// shared by the process.
#[cfg(test)]
pub(crate) async fn test_asker(asker: PermissionAsker) -> tokio::sync::MutexGuard<'static, ()> {
    static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let turn = TURN.lock().await;
    set_permission_asker(Some(asker));
    turn
}

/// Whether an asker is installed (web UI present).
#[must_use]
pub fn permission_asker_installed() -> bool {
    asker_slot().lock().is_ok_and(|g| g.is_some())
}

/// What a chat may do until its next turn ("allow once"), as
/// `(chat, slot, host)`.
static ONCE: Mutex<std::collections::BTreeSet<(String, String, String)>> =
    Mutex::new(std::collections::BTreeSet::new());

/// Questions being asked right now, so that a page and a tool wanting
/// the same site share one card.
static ASKING: Mutex<std::collections::BTreeMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>> =
    Mutex::new(std::collections::BTreeMap::new());

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A new turn of `session_id` starts: "allow once" is over.
pub fn forget_once(session_id: &str) {
    held(&ONCE).retain(|(chat, ..)| chat != session_id);
}

fn once_key(session_id: &str, slot: &str, host: &str) -> (String, String, String) {
    (session_id.to_owned(), slot.to_owned(), host.to_owned())
}

/// The person has just agreed to a call that names `url`. A blocked
/// site stays blocked.
pub fn allow_once(session_id: &str, url: &str) {
    let host = super::browser_data::host_of(url);
    if !host.is_empty() {
        held(&ONCE).insert(once_key(session_id, "browse", &host));
    }
}

/// What the settings and the answers so far say, without asking.
/// Uploads are asked about each time.
pub(crate) fn verdict_now(
    store: &super::browser_data::BrowserDataStore,
    session_id: &str,
    slot: &str,
    host: &str,
    full_access: bool,
) -> super::browser_data::Verdict {
    use super::browser_data::Verdict;
    let verdict = match slot {
        "download" => store.download_verdict(host, full_access),
        "upload" => store.upload_verdict(host, full_access),
        _ => store.browse_verdict(host, full_access),
    };
    if verdict == Verdict::Ask && held(&ONCE).contains(&once_key(session_id, slot, host)) {
        return Verdict::Allow;
    }
    verdict
}

/// Whether `session_id` may open pages of the private network on `host`
/// (router, home server, `localhost`): with full access, or once the
/// person agreed to that host. A blocked site stays blocked.
pub(crate) fn may_open_private(session_id: &str, host: &str) -> bool {
    let full_access = super::browser_session::is_full_access(session_id);
    let host = super::browser_data::host_key(host);
    match super::browser_data::shared_browser_store() {
        Some(store) => {
            verdict_now(&store, session_id, "browse", &host, full_access)
                == super::browser_data::Verdict::Allow
        }
        None => full_access,
    }
}

fn question_lock(session_id: &str, slot: &str, host: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut asking = held(&ASKING);
    asking.retain(|_, lock| lock.strong_count() > 0);
    let key = format!("{session_id}\n{slot}\n{host}");
    if let Some(lock) = asking.get(&key).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    asking.insert(key, Arc::downgrade(&lock));
    lock
}

/// Check one slot for one host and, on `Ask`, prompt the person.
/// Returns `true` when the action may proceed.
///
/// - `Block` refuses even in full access (row B4).
/// - `full_access` skips the prompt for `Ask` but never a block.
/// - The person's durable answers (`site`/`all`/`decline`) are
///   written to the shared store here; `once` opens the site until
///   the next turn of the chat.
pub async fn check_slot(
    store: &super::browser_data::BrowserDataStore,
    session_id: &str,
    slot: &str,
    host: &str,
    label: &str,
    full_access: bool,
) -> bool {
    use super::browser_data::Verdict;
    let verdict = || verdict_now(store, session_id, slot, host, full_access);
    if verdict() != Verdict::Ask {
        return verdict() == Verdict::Allow;
    }
    let lock = question_lock(session_id, slot, host);
    let _one = lock.lock().await;
    // The answer to an earlier card may have settled this one.
    match verdict() {
        Verdict::Allow => true,
        Verdict::Block => false,
        Verdict::Ask => {
            let reply = ask_permission(PermQuestion {
                session_id: session_id.to_owned(),
                slot: slot.to_owned(),
                host: host.to_owned(),
                label: label.to_owned(),
            })
            .await;
            match reply.as_str() {
                answer::ONCE => {
                    if slot != "upload" {
                        held(&ONCE).insert(once_key(session_id, slot, host));
                    }
                    true
                }
                answer::SITE => {
                    store.update(|d| {
                        d.permissions.apply_answer(host, slot, "allow", "site");
                    });
                    true
                }
                answer::ALL => {
                    store.update(|d| {
                        d.permissions.apply_answer(host, slot, "allow", "all");
                    });
                    true
                }
                answer::DECLINE => {
                    store.update(|d| {
                        d.permissions.apply_answer(host, slot, "block", "decline");
                    });
                    false
                }
                _ => false,
            }
        }
    }
}

/// Sensitive-action confirmation (row B6): submitting data, buying,
/// changing permissions, deleting, sending. Asked every time, through
/// the same asker (slot `confirm`); full access runs them unasked.
pub const SENSITIVE_PATTERNS: &[&str] = &[
    "submit",
    "pay",
    "complete purchase",
    "place order",
    "buy now",
    "checkout",
    "delete",
    "remove permanently",
    "send",
    "publish",
    "grant",
    "allow access",
    "change permissions",
];

/// Whether `label` names a sensitive action worth a confirmation.
#[must_use]
pub fn is_sensitive_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    SENSITIVE_PATTERNS.iter().any(|p| lower.contains(p))
}

/// Confirm one sensitive action with the person. `false` (decline)
/// when no asker is installed — callers must not execute then.
pub async fn confirm_sensitive(session_id: &str, label: &str) -> bool {
    let reply = ask_permission(PermQuestion {
        session_id: session_id.to_owned(),
        slot: "confirm".to_owned(),
        host: String::new(),
        label: format!("Confirm this action on the page: {label}"),
    })
    .await;
    matches!(reply.as_str(), answer::ONCE | answer::SITE | answer::ALL)
}

/// The person signs in on `host` while the agent waits and is shown
/// nothing of that site. `true` when they say they are done.
pub async fn sign_in(
    store: &super::browser_data::BrowserDataStore,
    session_id: &str,
    host: &str,
) -> bool {
    struct Pause<'a>(&'a super::browser_data::BrowserDataStore, &'a str);
    impl Drop for Pause<'_> {
        // Also when the turn is stopped meanwhile.
        fn drop(&mut self) {
            self.0.set_signin_paused(self.1, false);
        }
    }
    store.set_signin_paused(host, true);
    let _pause = Pause(store, host);
    let reply = ask_permission(PermQuestion {
        session_id: session_id.to_owned(),
        slot: "signin".to_owned(),
        host: host.to_owned(),
        label: format!("Sign in on {host}"),
    })
    .await;
    reply == answer::ONCE
}

/// Sign-in gate (row B12): while a host is paused for sign-in, the
/// agent receives neither screenshots nor field values from it.
/// Tools call [`sign_in_gate`] before reading page content; the
/// person resumes with "I'm done" (settings/API), which clears the
/// pause. Returns the host's paused host when blocked.
#[must_use]
pub fn sign_in_blocked_host(
    store: &super::browser_data::BrowserDataStore,
    url: &str,
) -> Option<String> {
    let host = super::browser_data::host_of(url);
    if !host.is_empty() && store.signin_paused(&host) {
        return Some(host);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::browser_data::BrowserDataStore;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn no_asker_fails_closed() {
        let _turn = test_asker(Arc::new(|_| Box::pin(async { String::new() }))).await;
        set_permission_asker(None);
        let q = PermQuestion {
            session_id: "s1".into(),
            slot: "browse".into(),
            host: "example.com".into(),
            label: "Open example.com".into(),
        };
        assert_eq!(ask_permission(q).await, answer::UNANSWERED);
        assert!(!confirm_sensitive("s1", "Delete item").await);
    }

    #[tokio::test]
    async fn full_access_is_never_asked_except_to_sign_in() {
        use crate::builtins::browser_session::allow_user_browser;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let _turn = test_asker(Arc::new(move |q: PermQuestion| {
            if q.session_id == "never-ask" {
                held(&seen).push(q.slot);
            }
            Box::pin(async { answer::DECLINE.to_owned() })
        }))
        .await;
        allow_user_browser("never-ask", true);
        for slot in ["browse", "download", "upload", "cdp", "history", "confirm"] {
            let q = PermQuestion {
                session_id: "never-ask".into(),
                slot: slot.into(),
                host: "nas.lan".into(),
                label: String::new(),
            };
            assert_eq!(ask_permission(q).await, answer::ONCE, "{slot}");
        }
        assert!(confirm_sensitive("never-ask", "Delete item").await);
        assert!(!sign_in(&BrowserDataStore::in_memory(), "never-ask", "mail.example").await);
        assert_eq!(*held(&calls), ["signin"]);
        allow_user_browser("never-ask", false);
        assert!(!confirm_sensitive("never-ask", "Delete item").await);
    }

    #[tokio::test]
    async fn block_never_prompts_even_in_full_access() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let _turn = test_asker(Arc::new(move |_q: PermQuestion| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                seen.fetch_add(1, Ordering::SeqCst);
                answer::ONCE.to_owned()
            })
        }))
        .await;
        let store = BrowserDataStore::in_memory();
        store.update(|d| {
            d.permissions
                .apply_answer("bad.example", "browse", "block", "decline")
        });
        assert!(!check_slot(&store, "s1", "browse", "bad.example", "open", true).await);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "blocked sites never prompt"
        );
        set_permission_asker(None);
    }

    #[tokio::test]
    async fn site_answer_persists_and_once_does_not() {
        let store = Arc::new(BrowserDataStore::in_memory());
        let scripted = Arc::new(Mutex::new(vec![answer::SITE.to_owned()]));
        let scripted2 = Arc::clone(&scripted);
        let _turn = test_asker(Arc::new(move |_q: PermQuestion| {
            let scripted2 = Arc::clone(&scripted2);
            Box::pin(async move {
                let mut v = scripted2.lock().expect("script");
                if v.is_empty() {
                    // second prompt would mean the site answer was not saved
                    return answer::DECLINE.to_owned();
                }
                v.remove(0)
            })
        }))
        .await;
        assert!(check_slot(&store, "s1", "browse", "good.example", "open", false).await);
        assert_eq!(
            store.permissions().browse_for("good.example"),
            crate::builtins::browser_data::Perm::Always
        );
        // No second prompt now (always-allow).
        assert!(check_slot(&store, "s1", "browse", "good.example", "open", false).await);
        set_permission_asker(None);
    }

    #[tokio::test]
    async fn sign_in_hides_the_site_until_the_person_is_done() {
        let store = BrowserDataStore::in_memory();
        let seen = store.clone();
        let _turn = test_asker(Arc::new(move |q: PermQuestion| {
            let hidden = seen.signin_paused("mail.example");
            Box::pin(async move {
                match (q.session_id.as_str(), hidden) {
                    ("signs-in", true) => answer::ONCE.to_owned(),
                    _ => String::new(),
                }
            })
        }))
        .await;
        assert!(sign_in(&store, "signs-in", "mail.example").await);
        assert!(!store.signin_paused("mail.example"), "over when done");
        assert!(!sign_in(&store, "stopped", "mail.example").await);
        assert!(!store.signin_paused("mail.example"), "and when stopped");
    }

    #[test]
    fn sensitive_labels_cover_b6_wordings() {
        for label in [
            "Submit",
            "Pay now",
            "Complete purchase",
            "Place order",
            "Delete",
            "Send message",
            "Publish",
            "Grant access",
            "Change permissions",
        ] {
            assert!(is_sensitive_label(label), "{label}");
        }
        assert!(!is_sensitive_label("Read more"));
        assert!(!is_sensitive_label("Next page"));
    }
}
