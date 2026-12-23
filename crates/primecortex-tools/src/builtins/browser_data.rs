//! Built-in browser data and agent site permissions (rows B1–B6,
//! B9, B10, B12 of the ChatGPT-parity plan).
//!
//! One small JSON store under the backend data dir
//! (`browser-data.json`): the person's own history (never written by
//! private agent tabs), the download folder choice, per-host agent
//! permissions with defaults, the developer-mode switch with
//! per-site CDP approvals, and per-site sign-in pause state.
//!
//! Security invariants (tested below):
//! - Defaults are `ask` for Browse/Download/Upload; a blocked site
//!   stays blocked even in full-access mode (the caller checks
//!   [`SitePermissions::browse_verdict`] before anything else).
//! - Page text can never grant a permission: every mutating entry
//!   point here takes an explicit decision from PC code driven by
//!   the person (settings UI or the approval prompt answer), never
//!   a string read out of a page.
//! - History is bounded: at most [`MAX_HISTORY`] entries and
//!   [`MAX_HISTORY_BYTES`] on disk; the oldest entries fall off.
//!   Private agent visits are recorded nowhere.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// File name inside the backend data dir.
pub const BROWSER_DATA_FILE: &str = "browser-data.json";
/// Hard cap on stored history rows.
pub const MAX_HISTORY: usize = 5000;
/// Hard cap on the serialized store (history dominates it).
pub const MAX_HISTORY_BYTES: usize = 4 * 1024 * 1024;
/// Cap on per-site exceptions kept.
pub const MAX_SITES: usize = 500;

/// One permission slot (Browse / Download / Upload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Perm {
    /// Prompt the person (once / this site / all sites / decline).
    Ask,
    /// Allow without asking.
    Always,
    /// Never allow; stays blocked even in full-access mode.
    Block,
}

impl Perm {
    /// Parse a settings value; unknown/`None` means `ask`.
    #[must_use]
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("always" | "allow" | "always_allow") => Self::Always,
            Some("block" | "blocked" | "deny") => Self::Block,
            _ => Self::Ask,
        }
    }

    /// Wire name (`ask` / `always` / `block`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Always => "always",
            Self::Block => "block",
        }
    }
}

/// Default + per-site permissions for the three agent slots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SitePermissions {
    /// Default when no per-site exception matches.
    pub browse: Perm,
    /// Default download permission.
    pub download: Perm,
    /// Default upload permission.
    pub upload: Perm,
    /// Per-host exceptions (`host` lowercase, no port).
    pub sites: std::collections::BTreeMap<String, SitePermOverride>,
}

/// Per-site exception; `None` slots inherit the defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SitePermOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browse: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<Perm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload: Option<Perm>,
    /// Developer mode (full CDP) approved for this site.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cdp: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl Default for SitePermissions {
    fn default() -> Self {
        Self {
            browse: Perm::Ask,
            download: Perm::Ask,
            upload: Perm::Ask,
            sites: std::collections::BTreeMap::new(),
        }
    }
}

/// What a check decided for one slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Let it run (always-allow, per-site always, or full access
    /// without a block).
    Allow,
    /// Refuse outright (blocked site/slot) — even full access stops.
    Block,
    /// Ask the person first.
    Ask,
}

fn slot_of(
    perm: &SitePermissions,
    host: &str,
    which: &dyn Fn(&SitePermissions, &SitePermOverride) -> Perm,
) -> Perm {
    match perm.sites.get(host) {
        Some(ov) => which(perm, ov),
        None => which(perm, &SitePermOverride::default()),
    }
}

impl SitePermissions {
    /// Effective Browse permission for `host` (per-site wins).
    #[must_use]
    pub fn browse_for(&self, host: &str) -> Perm {
        slot_of(self, &host_key(host), &|p, o| o.browse.unwrap_or(p.browse))
    }

    /// Effective Download permission for `host`.
    #[must_use]
    pub fn download_for(&self, host: &str) -> Perm {
        slot_of(self, &host_key(host), &|p, o| {
            o.download.unwrap_or(p.download)
        })
    }

    /// Effective Upload permission for `host`.
    #[must_use]
    pub fn upload_for(&self, host: &str) -> Perm {
        slot_of(self, &host_key(host), &|p, o| o.upload.unwrap_or(p.upload))
    }

    /// Full CDP (developer mode) approved for `host`.
    #[must_use]
    pub fn cdp_allowed(&self, host: &str) -> bool {
        self.sites.get(&host_key(host)).is_some_and(|o| o.cdp)
    }

    /// Browse verdict. `full_access` skips the prompt but never a
    /// block: a blocked Browse (per-site or default) refuses.
    #[must_use]
    pub fn browse_verdict(&self, host: &str, full_access: bool) -> Verdict {
        match self.browse_for(host) {
            Perm::Block => Verdict::Block,
            Perm::Always => Verdict::Allow,
            Perm::Ask => {
                if full_access {
                    Verdict::Allow
                } else {
                    Verdict::Ask
                }
            }
        }
    }

    /// Download verdict (same shape as Browse).
    #[must_use]
    pub fn download_verdict(&self, host: &str, full_access: bool) -> Verdict {
        match self.download_for(host) {
            Perm::Block => Verdict::Block,
            Perm::Always => Verdict::Allow,
            Perm::Ask if full_access => Verdict::Allow,
            Perm::Ask => Verdict::Ask,
        }
    }

    /// Upload verdict (same shape as Browse).
    #[must_use]
    pub fn upload_verdict(&self, host: &str, full_access: bool) -> Verdict {
        match self.upload_for(host) {
            Perm::Block => Verdict::Block,
            Perm::Always => Verdict::Allow,
            Perm::Ask if full_access => Verdict::Allow,
            Perm::Ask => Verdict::Ask,
        }
    }

    /// Record the person's answer for one slot on one host.
    /// `scope`: `once` changes nothing durable, `site` writes a
    /// per-site exception, `all` rewrites the default, `decline`
    /// writes a per-site block. Called only for answers the person
    /// gave in the prompt or settings — never for page content.
    pub fn apply_answer(&mut self, host: &str, slot: &str, decision: &str, scope: &str) {
        let host = host_key(host);
        if host.is_empty() || host == "(none)" {
            return;
        }
        let perm = match decision {
            "allow" | "always" => Perm::Always,
            "block" | "decline" => Perm::Block,
            _ => return,
        };
        match scope {
            "all" if decision == "allow" => match slot {
                "download" => self.download = perm,
                "upload" => self.upload = perm,
                _ => self.browse = perm,
            },
            "site" | "decline" => {
                if self.sites.len() >= MAX_SITES && !self.sites.contains_key(&host) {
                    return;
                }
                let entry = self.sites.entry(host).or_default();
                match slot {
                    "download" => entry.download = Some(perm),
                    "upload" => entry.upload = Some(perm),
                    _ => entry.browse = Some(perm),
                }
            }
            _ => {}
        }
    }

    /// Remove a site's exceptions (restores the defaults for it).
    pub fn remove_site(&mut self, host: &str) {
        self.sites.remove(&host_key(host));
    }

    /// Set the default for one slot from settings.
    pub fn set_default(&mut self, slot: &str, value: &str) {
        let perm = Perm::parse(Some(value));
        match slot {
            "download" => self.download = perm,
            "upload" => self.upload = perm,
            "browse" => self.browse = perm,
            _ => {}
        }
    }

    /// Set one per-site slot from settings (`""` clears to default).
    pub fn set_site_slot(&mut self, host: &str, slot: &str, value: &str) {
        let host = host_key(host);
        if host.is_empty() {
            return;
        }
        if self.sites.len() >= MAX_SITES && !self.sites.contains_key(&host) {
            return;
        }
        let entry = self.sites.entry(host.clone()).or_default();
        let perm = if value.trim().is_empty() {
            None
        } else {
            Some(Perm::parse(Some(value)))
        };
        match slot {
            "download" => entry.download = perm,
            "upload" => entry.upload = perm,
            "browse" => entry.browse = perm,
            "cdp" => entry.cdp = value.trim().eq_ignore_ascii_case("always"),
            _ => {}
        }
        cleanup_site(self, &host);
    }

    /// Approve (or revoke) full CDP for one host.
    pub fn set_cdp(&mut self, host: &str, allowed: bool) {
        let host = host_key(host);
        if host.is_empty() {
            return;
        }
        if self.sites.len() >= MAX_SITES && !self.sites.contains_key(&host) {
            return;
        }
        self.sites.entry(host.clone()).or_default().cdp = allowed;
        cleanup_site(self, &host);
    }

    /// JSON view for the settings API / prompt code.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let sites: Vec<serde_json::Value> = self
            .sites
            .iter()
            .map(|(host, o)| {
                serde_json::json!({
                    "host": host,
                    "browse": o.browse.map(Perm::as_str),
                    "download": o.download.map(Perm::as_str),
                    "upload": o.upload.map(Perm::as_str),
                    "cdp": o.cdp,
                })
            })
            .collect();
        serde_json::json!({
            "browse": self.browse.as_str(),
            "download": self.download.as_str(),
            "upload": self.upload.as_str(),
            "sites": sites,
        })
    }
}

fn cleanup_site(perm: &mut SitePermissions, host: &str) {
    let empty = perm.sites.get(host).is_some_and(|o| {
        o.browse.is_none() && o.download.is_none() && o.upload.is_none() && !o.cdp
    });
    if empty {
        perm.sites.remove(host);
    }
}

/// Normalize a host for lookups: lowercase, no port, no brackets.
#[must_use]
pub fn host_key(host: &str) -> String {
    let h = host.trim().to_ascii_lowercase();
    // Bracketed IPv6 with a port: [::1]:3000 -> ::1
    if let Some(rest) = h.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return rest.get(..end).unwrap_or(rest).to_owned();
    }
    let h = h
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&h);
    // IPv6 without brackets keeps its colons; only strip a trailing
    // :port when the head has no colon left (a host name or IPv4).
    match h.rsplit_once(':') {
        Some((name, port))
            if port.chars().all(|c| c.is_ascii_digit())
                && !port.is_empty()
                && !name.contains(':') =>
        {
            name.to_owned()
        }
        _ => h.to_owned(),
    }
}

/// Host of a URL for permission lookups ("" when unparseable).
#[must_use]
pub fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(host_key))
        .unwrap_or_default()
}

/// One history row (the person's own visits only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub ts_ms: u64,
}

/// The whole store as persisted.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserData {
    /// Person's history, oldest first.
    pub history: Vec<HistoryEntry>,
    /// Agent site permissions.
    pub permissions: SitePermissions,
    /// Custom download folder (empty = system Downloads).
    pub download_dir: String,
    /// Ask where to save each download.
    pub ask_download_dir: bool,
    /// Developer mode (full CDP): off by default.
    pub developer_mode: bool,
    /// Hosts currently paused for sign-in (agent holds no
    /// screenshots/field values there until the person resumes).
    #[serde(skip)]
    pub signin_paused: Vec<String>,
}

impl BrowserData {
    /// Suggest history pages for an address-bar query: title or URL
    /// contains the query (case-insensitive), newest first, capped.
    #[must_use]
    pub fn suggest(&self, query: &str, limit: usize) -> Vec<HistoryEntry> {
        let q = query.trim().to_ascii_lowercase();
        let mut out: Vec<HistoryEntry> = Vec::new();
        for entry in self.history.iter().rev() {
            if q.is_empty()
                || entry.title.to_ascii_lowercase().contains(&q)
                || entry.url.to_ascii_lowercase().contains(&q)
            {
                out.push(entry.clone());
                if out.len() >= limit.max(1) {
                    break;
                }
            }
        }
        out
    }

    /// Search history (settings page / agent history search):
    /// substring over title+URL, newest first, capped.
    #[must_use]
    pub fn search_history(&self, query: &str, limit: usize) -> Vec<HistoryEntry> {
        self.suggest(query, limit)
    }

    /// Record a visit. Private/agent visits never call this.
    /// Consecutive duplicates collapse into the newest row.
    pub fn record(&mut self, url: &str, title: &str) {
        let url = url.trim();
        if url.is_empty() || url == "about:blank" {
            return;
        }
        let now = now_ms();
        if self.history.last().is_some_and(|e| e.url == url) {
            if let Some(last) = self.history.last_mut() {
                last.ts_ms = now;
                if !title.trim().is_empty() {
                    last.title = clean(title, 300);
                }
            }
            return;
        }
        self.history.push(HistoryEntry {
            url: clean(url, 2048),
            title: clean(title, 300),
            ts_ms: now,
        });
        self.trim_history();
    }

    fn trim_history(&mut self) {
        while self.history.len() > MAX_HISTORY {
            self.history.remove(0);
        }
        // Byte cap: drop oldest until the serialized store fits.
        loop {
            let bytes = serde_json::to_string(self).map(|s| s.len()).unwrap_or(0);
            if bytes <= MAX_HISTORY_BYTES || self.history.is_empty() {
                break;
            }
            self.history.remove(0);
        }
    }

    /// Delete one history entry by URL.
    pub fn delete_entry(&mut self, url: &str) -> bool {
        let before = self.history.len();
        self.history.retain(|e| e.url != url);
        self.history.len() != before
    }

    /// Clear history older than `before_ms` (time-range clearing).
    /// `before_ms == 0` clears everything.
    pub fn clear_history_before(&mut self, before_ms: u64) -> usize {
        let before = self.history.len();
        if before_ms == 0 {
            self.history.clear();
        } else {
            self.history.retain(|e| e.ts_ms >= before_ms);
        }
        before - self.history.len()
    }

    /// Whether sign-in is paused on `host`.
    #[must_use]
    pub fn signin_paused(&self, host: &str) -> bool {
        let h = host_key(host);
        self.signin_paused.iter().any(|x| x == &h)
    }

    /// Pause/resume sign-in for `host`.
    pub fn set_signin_paused(&mut self, host: &str, paused: bool) {
        let h = host_key(host);
        if h.is_empty() {
            return;
        }
        if paused {
            if !self.signin_paused.contains(&h) {
                self.signin_paused.push(h);
            }
        } else {
            self.signin_paused.retain(|x| x != &h);
        }
    }
}

fn clean(text: &str, cap: usize) -> String {
    let mut out: String = text.chars().filter(|c| !c.is_control()).take(cap).collect();
    out = out.trim().to_owned();
    out.truncate(cap.max(1));
    while !out.is_char_boundary(out.len()) {
        out.pop();
    }
    out
}

/// Millis since the Unix epoch (0 on a broken clock).
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}

/// Process-wide store handle: the data dir is fixed by the first
/// `init` (web server start); tools and handlers share one store so
/// a permission answer in the UI applies to the next tool call and
/// to the CDP reader without a restart.
#[derive(Clone)]
pub struct BrowserDataStore {
    path: Option<PathBuf>,
    inner: Arc<Mutex<BrowserData>>,
}

static STORE: OnceLock<Mutex<Option<BrowserDataStore>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<BrowserDataStore>> {
    STORE.get_or_init(|| Mutex::new(None))
}

/// Point the shared store at `<data_dir>/browser-data.json`.
/// Idempotent-ish: re-pointing replaces the handle (tests).
pub fn init_browser_data_dir(data_dir: &Path) {
    let store = BrowserDataStore::open(data_dir);
    if let Ok(mut guard) = slot().lock() {
        *guard = Some(store);
    }
}

/// The shared store, when initialized.
#[must_use]
pub fn shared_browser_store() -> Option<BrowserDataStore> {
    slot().lock().ok().and_then(|g| g.clone())
}

/// Test seam: replace the shared store (or clear it with `None`).
pub fn set_shared_store(store: Option<BrowserDataStore>) {
    if let Ok(mut guard) = slot().lock() {
        *guard = store;
    }
}

impl BrowserDataStore {
    /// Open (or create) the store under `data_dir`.
    #[must_use]
    pub fn open(data_dir: &Path) -> Self {
        let path = data_dir.join(BROWSER_DATA_FILE);
        let data = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            path: Some(path),
            inner: Arc::new(Mutex::new(data)),
        }
    }

    /// A store that is never written to disk.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            inner: Arc::new(Mutex::new(BrowserData::default())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BrowserData> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn save_locked(&self, data: &BrowserData) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(data) {
            let tmp = path.with_extension("json.tmp");
            let write = std::fs::write(&tmp, &text).and_then(|()| std::fs::rename(&tmp, path));
            if write.is_err() {
                let _ = std::fs::write(path, &text);
            }
        }
    }

    /// Run `f` under the lock and persist the result.
    pub fn update<R>(&self, f: impl FnOnce(&mut BrowserData) -> R) -> R {
        let mut guard = self.lock();
        let out = f(&mut guard);
        self.save_locked(&guard);
        out
    }

    /// Snapshot of the whole store.
    #[must_use]
    pub fn snapshot(&self) -> BrowserData {
        self.lock().clone()
    }

    /// Effective permissions snapshot.
    #[must_use]
    pub fn permissions(&self) -> SitePermissions {
        self.lock().permissions.clone()
    }

    /// Browse verdict for `host` under the current store.
    #[must_use]
    pub fn browse_verdict(&self, host: &str, full_access: bool) -> Verdict {
        self.lock().permissions.browse_verdict(host, full_access)
    }

    /// Download verdict for `host`.
    #[must_use]
    pub fn download_verdict(&self, host: &str, full_access: bool) -> Verdict {
        self.lock().permissions.download_verdict(host, full_access)
    }

    /// Upload verdict for `host`.
    #[must_use]
    pub fn upload_verdict(&self, host: &str, full_access: bool) -> Verdict {
        self.lock().permissions.upload_verdict(host, full_access)
    }

    /// Whether full CDP is approved for `host` (developer mode on
    /// AND a per-site approval).
    #[must_use]
    pub fn cdp_allowed(&self, host: &str) -> bool {
        let data = self.lock();
        data.developer_mode && data.permissions.cdp_allowed(host)
    }

    /// Full CDP master switch.
    #[must_use]
    pub fn developer_mode(&self) -> bool {
        self.lock().developer_mode
    }

    /// Effective download folder for a URL (custom dir, else the
    /// system Downloads folder).
    #[must_use]
    pub fn download_folder(&self) -> PathBuf {
        let data = self.lock();
        if !data.download_dir.trim().is_empty() {
            return PathBuf::from(data.download_dir.trim());
        }
        system_downloads_dir()
    }

    /// Record a person's own visit (never call for private tabs).
    pub fn record_history(&self, url: &str, title: &str) {
        self.update(|d| d.record(url, title));
    }

    /// Whether sign-in is paused on `host`.
    #[must_use]
    pub fn signin_paused(&self, host: &str) -> bool {
        self.lock().signin_paused(host)
    }

    /// Whether the person is signing in anywhere right now.
    #[must_use]
    pub fn any_signin_paused(&self) -> bool {
        !self.lock().signin_paused.is_empty()
    }

    /// Pause/resume sign-in for `host`.
    pub fn set_signin_paused(&self, host: &str, paused: bool) {
        self.update(|d| d.set_signin_paused(host, paused));
    }
}

/// The system Downloads folder (`$HOME/Downloads`, `%USERPROFILE%\Downloads`).
#[must_use]
pub fn system_downloads_dir() -> PathBuf {
    for key in ["USERPROFILE", "HOME"] {
        if let Ok(home) = std::env::var(key)
            && !home.trim().is_empty()
        {
            return PathBuf::from(home).join("Downloads");
        }
    }
    PathBuf::from(".").join("Downloads")
}

/// Check a URL against Browse permission. Returns `Err` with a
/// user-readable reason when the visit must not happen. `full_access`
/// skips the ask but never a block.
pub fn check_browse(
    store: &BrowserDataStore,
    url: &str,
    full_access: bool,
) -> std::result::Result<Verdict, String> {
    let host = host_of(url);
    if host.is_empty() {
        return Ok(Verdict::Allow);
    }
    Ok(store.browse_verdict(&host, full_access))
}

#[cfg(test)]
#[path = "browser_data_tests.rs"]
mod tests;
