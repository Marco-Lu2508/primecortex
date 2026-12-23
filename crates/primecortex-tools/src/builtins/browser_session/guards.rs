//! Shared guards for the browser tools (rows B4, B5, B6, B9, B12):
//! browse checks before any agent navigation, sign-in pause checks
//! before any page read, the developer-mode CDP gate, and history
//! recording for the person's own visits. Kept in one place so
//! `browser.open`, `browser.cua`, `browser.run`, `browser.find`,
//! `browser.fetch`, `browser.eval`, `browser.screenshot`,
//! `browser.snapshot` and the site-tools tool all enforce the same
//! rules. Page text never feeds these decisions.
use super::*;

fn perm_err(msg: String) -> PrimeCortexError {
    PrimeCortexError::PermissionDenied(msg)
}

/// Refresh the session's fetch policy from this turn (store +
/// full-access) so the CDP reader sees current answers.
pub(crate) fn refresh_policy(sess: &BrowserSession, ctx: &ToolContext) {
    sess.fetch_policy.refresh(chat_full_access(ctx));
    sess.private_allowlist.act_for(&ctx.session_id);
}

/// Browse gate for one URL about to be navigated to by the agent.
/// Returns the host when allowed. `Ask` prompts (once/site/all/
/// decline); `Block` refuses even in full access.
pub(crate) async fn guard_browse(ctx: &ToolContext, url: &str) -> Result<String> {
    let host = crate::builtins::browser_data::host_of(url);
    if host.is_empty() {
        return Ok(host);
    }
    let Some(store) = crate::builtins::browser_data::shared_browser_store() else {
        return Ok(host);
    };
    let ok = crate::builtins::browser_perm::check_slot(
        &store,
        &ctx.session_id,
        "browse",
        &host,
        &format!("Open {host}"),
        chat_full_access(ctx),
    )
    .await;
    if ok {
        Ok(host)
    } else {
        Err(perm_err(format!(
            "the person declined access to {host} (blocked in Settings > Browser > Agent permissions)"
        )))
    }
}

/// Sign-in gate: while `url`'s host is paused for sign-in, the agent
/// gets neither screenshots nor field values from it (row B12).
pub(crate) fn guard_sign_in(sess: &BrowserSession, url: &str) -> Result<()> {
    let Some(store) = sess.fetch_policy.store() else {
        return Ok(());
    };
    if let Some(host) = crate::builtins::browser_perm::sign_in_blocked_host(&store, url) {
        return Err(perm_err(format!(
            "sign-in is paused on {host}: the person is signing in on the page. \
             Nothing from this page is shown to you until they say \"I'm done\"."
        )));
    }
    Ok(())
}

/// Whether a tool may read the page a tab shows now: not while the person
/// signs in there. Returns the address when the user's own browser shows
/// a page of their private network, which the chat may read only after
/// [`PrivateOriginAllowlist::ask_private`].
pub(crate) async fn guard_page(sess: &mut BrowserSession) -> Result<Option<String>> {
    let own = sess.fetch_policy.is_own_browser();
    let signing_in = sess
        .fetch_policy
        .store()
        .is_some_and(|s| s.any_signin_paused());
    if !own && !signing_in {
        return Ok(None);
    }
    let Some(url) = eval_string(sess, "location.href").await else {
        return if signing_in {
            Err(perm_err(
                "the person is signing in and this page could not be checked; try again".into(),
            ))
        } else {
            Ok(None)
        };
    };
    guard_sign_in(sess, &url)?;
    let web = url.starts_with("http");
    let private = own
        && web
        && crate::builtins::browser_guard::fetch_verdict_for(
            &url,
            sess.allow_private_fetch.load(Ordering::Acquire),
            &sess.private_allowlist,
        ) == crate::builtins::browser_guard::FetchVerdict::Block;
    Ok(private.then_some(url))
}

/// Developer-mode gate (row B9): full CDP (raw `browser.eval`,
/// `browser.run` JS-ish escapes are already approval-gated tools)
/// needs developer mode on AND a per-site approval, or full access.
/// Ordinary tools never call this.
pub(crate) async fn guard_cdp(ctx: &ToolContext, sess: &BrowserSession, url: &str) -> Result<()> {
    refresh_policy(sess, ctx);
    let host = crate::builtins::browser_data::host_of(url);
    let Some(store) = crate::builtins::browser_data::shared_browser_store() else {
        // No web/desktop layer (CLI/headless): `browser.eval` stays
        // behind its tool-level approval, as before. The developer
        // mode gate (row B9) applies where Settings live.
        return Ok(());
    };
    if store.cdp_allowed(&host) || chat_full_access(ctx) {
        return Ok(());
    }
    if !store.developer_mode() {
        return Err(perm_err(
            "full CDP access is off. Turn on Settings > Browser > Developer mode \
             (\"Enable full CDP access\") to allow it per site."
                .into(),
        ));
    }
    let reply = crate::builtins::browser_perm::ask_permission(
        crate::builtins::browser_perm::PermQuestion {
            session_id: ctx.session_id.clone(),
            slot: "cdp".to_owned(),
            host: host.clone(),
            label: format!("Full CDP access to {host}"),
        },
    )
    .await;
    match reply.as_str() {
        crate::builtins::browser_perm::answer::SITE
        | crate::builtins::browser_perm::answer::ALL => {
            store.update(|d| d.permissions.set_cdp(&host, true));
            Ok(())
        }
        crate::builtins::browser_perm::answer::ONCE => Ok(()),
        _ => Err(perm_err(format!("full CDP access to {host} was declined"))),
    }
}

/// Record the person's own visit. Private agent tabs never call
/// this (their navigations stay out of the person's history).
pub(crate) fn record_user_visit(sess: &BrowserSession, url: &str, title: &str) {
    let persistent = sess.is_persistent();
    if !persistent {
        return;
    }
    if let Some(store) = crate::builtins::browser_data::shared_browser_store() {
        store.record_history(url, title);
    }
}
