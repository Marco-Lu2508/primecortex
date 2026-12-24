//! The browser the user sees: the panel beside the chat, with their own
//! logins.
//!
//! In the desktop app these are the tabs of [`USER_PROFILE`], in the web
//! UI it is the persistent `"shared"` session, in which every further
//! chat has a tab of its own. The agent works there when
//! the user approved `browser.open_profile`, or when they gave it full
//! access for the chat; otherwise it gets a private session.
use super::*;
use std::sync::MutexGuard;

/// Profile name of the user's own browser.
pub(crate) const USER_PROFILE: &str = "user";

/// Profile directory of the panel's browser (web UI only).
static PANEL_PROFILE: Mutex<Option<PathBuf>> = Mutex::new(None);
static FULL_ACCESS: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
/// Panel tab each chat works in, so it never replaces the user's page.
static AGENT_TABS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
/// One launch or tab change at a time.
static OPENING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Name the profile directory of the web UI's browser panel.
pub fn set_browser_panel_profile(dir: Option<PathBuf>) {
    *held(&PANEL_PROFILE) = dir;
}

fn panel_profile() -> Option<PathBuf> {
    held(&PANEL_PROFILE).clone()
}

/// Whether a web UI shows the sessions of this process.
pub(crate) fn has_panel() -> bool {
    panel_profile().is_some()
}

/// A turn starts: whether the user gave this chat full access, which
/// includes their browser.
pub fn allow_user_browser(session_id: &str, allowed: bool) {
    crate::builtins::browser_perm::forget_once(session_id);
    let mut set = held(FULL_ACCESS.get_or_init(Mutex::default));
    if allowed {
        set.insert(session_id.to_owned());
    } else {
        set.remove(session_id);
    }
}

type ResizedTab = (String, std::sync::Arc<super::CdpConn>);

/// Visible tabs that show a page in a test size, by chat.
static RESIZED: Mutex<Vec<ResizedTab>> = Mutex::new(Vec::new());

/// Tell the desktop app whether the agent of a chat is working. Its tab
/// keeps running behind other tabs as long as it does.
async fn report_work(session_id: &str, working: bool) {
    if let Some(shell) = native_browser() {
        let body =
            serde_json::json!({ "op": "chat_works", "chat": session_id, "working": working });
        // Without it the tab only pauses in the background.
        let _ = shell.request(body).await;
    }
}

/// A turn begins.
pub async fn browser_turn_begins(session_id: &str) {
    report_work(session_id, true).await;
}

/// A turn is over: pages have the size of the panel again.
pub async fn browser_turn_over(session_id: &str) {
    report_work(session_id, false).await;
    let tabs: Vec<ResizedTab> = held(&RESIZED)
        .extract_if(.., |(chat, _)| chat == session_id)
        .collect();
    for (_, conn) in tabs {
        let _ = conn
            .call(
                "Emulation.clearDeviceMetricsOverride",
                serde_json::json!({}),
            )
            .await;
    }
}

impl BrowserSession {
    /// A test size for a visible tab, at most the size of its panel, until
    /// the turn of `chat` ends.
    pub(crate) async fn limit_viewport(&mut self, chat: &str, w: u32, h: u32) -> (u32, u32) {
        let clear = "Emulation.clearDeviceMetricsOverride";
        let _ = self.cdp(clear, serde_json::json!({})).await;
        super::sync_native_viewport(self).await;
        held(&RESIZED).push((chat.to_owned(), std::sync::Arc::clone(&self.conn)));
        (w.min(self.width), h.min(self.height))
    }
}

pub(crate) fn user_browser_available() -> bool {
    native_browser().is_some() || has_panel()
}

pub(crate) fn has_full_access(ctx: &ToolContext) -> bool {
    user_browser_available()
        && held(FULL_ACCESS.get_or_init(Mutex::default)).contains(&ctx.session_id)
}

/// Chats whose agent has to wait because the person drives the browser.
static TAKEOVER: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();

/// The person takes the browser over from a chat's agent, or returns it.
pub fn set_browser_takeover(chat: &str, on: bool) {
    let mut set = held(TAKEOVER.get_or_init(Mutex::default));
    if on {
        set.insert(chat.to_owned());
    } else {
        set.remove(chat);
    }
}

/// Refuses browser tools while the person drives. Checked where every
/// tool call passes, so no tool can forget it.
pub(crate) fn check_takeover(ctx: &ToolContext, tool: &str) -> Result<()> {
    if tool.starts_with("browser.")
        && held(TAKEOVER.get_or_init(Mutex::default)).contains(&ctx.session_id)
    {
        return Err(PrimeCortexError::PermissionDenied(
            "the user has taken over the browser and is working in it. Stop here, say what is \
             left to do, and continue when they return control."
                .into(),
        ));
    }
    Ok(())
}

/// Full access for permission verdicts: the chat's approval mode, whether
/// or not its browser is visible.
pub(crate) fn chat_full_access(ctx: &ToolContext) -> bool {
    is_full_access(&ctx.session_id)
}

pub(crate) fn is_full_access(session_id: &str) -> bool {
    held(FULL_ACCESS.get_or_init(Mutex::default)).contains(session_id)
}

/// Pages nobody minds losing.
fn is_start_page(url: &str) -> bool {
    if url.is_empty() || url.starts_with("about:") || url.starts_with("chrome:") {
        return true;
    }
    reqwest::Url::parse(url).is_ok_and(|u| {
        u.path() == "/"
            && u.host_str()
                .is_some_and(|h| h.starts_with("www.google.") || h.starts_with("google."))
            && !u.query_pairs().any(|(k, _)| k == "q")
    })
}

/// Open `url` where the user sees it and return the session key.
pub(crate) async fn open_user_browser(
    ctx: &ToolContext,
    url: Option<&str>,
    allowlist: Arc<PrivateOriginAllowlist>,
) -> Result<String> {
    let _one = OPENING.lock().await;
    let url = url.map(str::trim).filter(|u| !u.is_empty());
    let key = match native_browser() {
        Some(shell) => open_in_app(ctx, shell, url, allowlist).await?,
        None => open_in_panel(ctx, url, allowlist).await?,
    };
    remember_last_browser_session(ctx, &key);
    Ok(key)
}

/// Desktop app: the chat keeps one tab among the user's own.
async fn open_in_app(
    ctx: &ToolContext,
    shell: NativeBrowser,
    url: Option<&str>,
    allowlist: Arc<PrivateOriginAllowlist>,
) -> Result<String> {
    let key = ctx.session_id.clone();
    if let Ok(arc) = lookup_web_browser(&key) {
        let mut s = arc.lock().await;
        let mine = s.native.as_ref().is_some_and(|t| t.profile == USER_PROFILE);
        if mine && !s.tab_closed() {
            let target = s.active_target_id.clone();
            shell
                .request(serde_json::json!({ "op": "activate", "target_id": target }))
                .await?;
            if let Some(u) = url {
                s.cdp("Page.navigate", serde_json::json!({ "url": u }))
                    .await?;
            }
            return Ok(key);
        }
    }
    close_browser_session(&key).await;
    let sess = launch_native_session(shell, &key, USER_PROFILE, true, url, allowlist).await?;
    insert_browser_session(&key, Arc::new(tokio::sync::Mutex::new(sess)))?;
    Ok(key)
}

/// Web UI: the panel's session, launched when it is not running yet.
async fn open_in_panel(
    ctx: &ToolContext,
    url: Option<&str>,
    allowlist: Arc<PrivateOriginAllowlist>,
) -> Result<String> {
    if !shared_is_free(ctx) || lookup_web_browser(&ctx.session_id).is_ok() {
        // Another chat works in the browser: a tab of its own.
        if lookup_web_browser(SHARED_BROWSER_SESSION).is_ok() {
            return open_own_tab(ctx, url).await;
        }
        close_browser_session(&ctx.session_id).await;
    }
    let key = SHARED_BROWSER_SESSION;
    let running = match lookup_web_browser(key) {
        Ok(arc) => {
            let mut s = arc.lock().await;
            if s.is_persistent() {
                refresh_policy(&s, ctx);
                let page = eval_string(&mut s, "location.href").await;
                Some((s.active_target_id.clone(), page.unwrap_or_default()))
            } else {
                // A private one from before; it has none of the logins.
                drop(s);
                close_browser_session(key).await;
                None
            }
        }
        Err(_) => None,
    };
    let tabs = AGENT_TABS.get_or_init(Mutex::default);
    let own_tab = held(tabs).get(&ctx.session_id).cloned();
    match running {
        Some((active, page))
            if url.is_some() && own_tab.as_ref() != Some(&active) && !is_start_page(&page) =>
        {
            web_browser_new_tab(key, url).await?;
        }
        _ => {
            web_browser_open_with(key, url, panel_profile().as_deref(), 1280, 800, allowlist)
                .await?;
        }
    }
    let active = lookup_web_browser(key)?
        .lock()
        .await
        .active_target_id
        .clone();
    held(tabs).insert(ctx.session_id.clone(), active);
    Ok(key.to_owned())
}

/// Open a browser for a tool that needs one: nothing is running, or the
/// chat goes to a page for the first time and must not take over the tab
/// the user is looking at.
pub(crate) async fn open_on_demand(
    ctx: &ToolContext,
    key: String,
    url: Option<&str>,
    allowlist: &Arc<PrivateOriginAllowlist>,
) -> Result<(String, bool)> {
    let missing = lookup_web_browser(&key).is_err();
    let first_visit = url.is_some() && last_browser_session(ctx).is_none();
    let own = key == ctx.session_id;
    let shared = key == SHARED_BROWSER_SESSION;
    let needed = (missing && (own || shared)) || (shared && first_visit);
    if needed && has_full_access(ctx) {
        let key = open_user_browser(ctx, url, Arc::clone(allowlist)).await?;
        return Ok((key, true));
    }
    if missing && own {
        let allowlist = Arc::clone(allowlist);
        web_browser_open_as(&key, &key, url, None, 1280, 800, allowlist).await?;
    } else if missing {
        web_browser_open_with(&key, url, None, 1280, 800, Arc::clone(allowlist)).await?;
    }
    Ok((key, missing))
}

/// Whether `key` is the user's own browser, which tools must not close.
pub(crate) async fn is_user_browser(key: &str) -> bool {
    match lookup_web_browser(key) {
        Ok(arc) if key == SHARED_BROWSER_SESSION && has_panel() => arc.lock().await.is_persistent(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_empty_pages_are_replaced() {
        for url in [
            "",
            "about:blank",
            "https://www.google.com/",
            "https://www.google.com/?zx=1797950648072",
        ] {
            assert!(is_start_page(url), "{url}");
        }
        for url in [
            "https://mail.google.com/mail/u/0/",
            "https://www.google.com/search?q=x",
            "https://www.google.com/?q=x",
            "https://example.com/",
        ] {
            assert!(!is_start_page(url), "{url}");
        }
    }

    #[tokio::test]
    async fn full_access_is_per_chat_and_needs_a_visible_browser() {
        let _guard = fake_shared_lock().lock().await;
        let ctx = |id: &str| ToolContext {
            cwd: ".".into(),
            session_id: id.into(),
        };
        allow_user_browser("ub-a", true);
        assert!(!has_full_access(&ctx("ub-a")), "no panel, no user browser");
        set_browser_panel_profile(Some(std::env::temp_dir().join("ub-panel")));
        assert!(has_full_access(&ctx("ub-a")));
        assert!(!has_full_access(&ctx("ub-b")));
        allow_user_browser("ub-a", false);
        assert!(!has_full_access(&ctx("ub-a")));
        set_browser_panel_profile(None);
    }

    #[test]
    fn a_takeover_stops_every_browser_tool_of_that_chat_only() {
        let ctx = |id: &str| ToolContext {
            cwd: ".".into(),
            session_id: id.into(),
        };
        set_browser_takeover("take-a", true);
        for tool in ["browser.cua", "browser.run", "browser.open"] {
            assert!(check_takeover(&ctx("take-a"), tool).is_err(), "{tool}");
        }
        assert!(check_takeover(&ctx("take-a"), "fs.read").is_ok());
        assert!(check_takeover(&ctx("take-b"), "browser.cua").is_ok());
        set_browser_takeover("take-a", false);
        assert!(check_takeover(&ctx("take-a"), "browser.cua").is_ok());
    }
}
