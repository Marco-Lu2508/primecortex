//! Native Pure-Rust Plugins (no MCP required).
//!
//! Ships a complete built-in plugin catalog modeled after modern assistant
//! ecosystems (GitHub + automatic local-Git fallback, Live Browser, Web Search,
//! Code Mode Sandbox, Terminal, Rust Vault, Canvas/Presentations, Calendar/iCal,
//! Email, Slack, Discord, Telegram, Notion, Linear).
//!
//! Configuration & credentials persist under `<data_dir>/native-plugins.json`
//! with `0o600` permissions on Unix. Every external network plugin returns an
//! honest error or falls back to local mode (e.g. GitHub -> local `git`) when
//! no credentials are configured — never fakes success.

use super::path::{optional_string, optional_usize, required_string, resolve_confined};
use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Static descriptor for a native Pure-Rust plugin displayed in the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativePluginSpec {
    pub id: String,
    pub name: String,
    pub category: String,
    pub description: String,
    pub default_enabled: bool,
    pub auth_kind: String,
    pub fallback_mode: Option<String>,
    pub fields: Vec<PluginFieldSpec>,
    pub tools: Vec<String>,
}

/// Configuration field shown in the Plugins drawer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginFieldSpec {
    pub key: String,
    pub label: String,
    pub placeholder: String,
    pub secret: bool,
}

/// Persisted user settings for one native plugin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NativePluginEntry {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    #[serde(default)]
    pub account: Option<String>,
}

/// On-disk container `<data_dir>/native-plugins.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NativePluginsConfig {
    #[serde(default)]
    pub plugins: BTreeMap<String, NativePluginEntry>,
}

/// Sanitized view sent to the Web UI (secret fields are masked, never echoed).
#[derive(Debug, Clone, Serialize)]
pub struct NativePluginView {
    pub id: String,
    pub name: String,
    pub category: String,
    pub description: String,
    pub enabled: bool,
    pub connected: bool,
    pub status_label: String,
    pub auth_kind: String,
    pub fallback_mode: Option<String>,
    pub account: Option<String>,
    pub fields: Vec<PluginFieldSpec>,
    pub configured_keys: Vec<String>,
    pub public_settings: BTreeMap<String, String>,
    pub tools: Vec<String>,
    pub oauth_family: Option<String>,
    pub oauth_label: Option<String>,
    pub oauth_console_url: Option<String>,
    pub oauth_app_configured: bool,
    pub auth_method: Option<String>,
}

/// Latest Canvas artifact pushed by `canvas.render` so the split-pane tab updates live.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanvasArtifact {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub html: String,
    pub updated_at_unix: u64,
}

static CANVAS_STORE: OnceLock<Mutex<Vec<CanvasArtifact>>> = OnceLock::new();

fn canvas_store() -> &'static Mutex<Vec<CanvasArtifact>> {
    CANVAS_STORE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Return all rendered Canvas pages/presentations for the right-hand split pane.
#[must_use]
pub fn list_canvas_artifacts() -> Vec<CanvasArtifact> {
    canvas_store().lock().map(|g| g.clone()).unwrap_or_default()
}

/// Push or update a Canvas page/presentation artifact.
pub fn upsert_canvas_artifact(title: &str, kind: &str, html: &str) -> CanvasArtifact {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let slug: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(32)
        .collect();
    let id = if slug.is_empty() {
        format!("canvas-{ts}")
    } else {
        slug
    };
    let art = CanvasArtifact {
        id: id.clone(),
        title: title.to_owned(),
        kind: kind.to_owned(),
        html: html.to_owned(),
        updated_at_unix: ts,
    };
    if let Ok(mut g) = canvas_store().lock() {
        if let Some(slot) = g.iter_mut().find(|a| a.id == id) {
            *slot = art.clone();
        } else {
            g.push(art.clone());
            if g.len() > 24 {
                g.remove(0);
            }
        }
    }
    art
}

fn field(key: &str, label: &str, placeholder: &str, secret: bool) -> PluginFieldSpec {
    PluginFieldSpec {
        key: key.to_owned(),
        label: label.to_owned(),
        placeholder: placeholder.to_owned(),
        secret,
    }
}

/// Complete catalog of built-in Pure-Rust plugins.
#[must_use]
pub fn builtin_plugin_catalog() -> Vec<NativePluginSpec> {
    let mut list = vec![
        NativePluginSpec {
            id: "github".into(),
            name: "GitHub & Local Git".into(),
            category: "Developer".into(),
            description: "Native Pure-Rust GitHub API (repos, issues, PRs, push) with optional OAuth/PAT login — falls back seamlessly to local Git for private projects.".into(),
            default_enabled: true,
            auth_kind: "github_oauth_or_pat".into(),
            fallback_mode: Some("Local Git (offline)".into()),
            fields: vec![
                field("token", "GitHub Token (PAT or OAuth)", "ghp_... or github_pat_...", true),
                field("oauth_client_id", "OAuth Device-Flow Client ID (optional)", "Iv1.xxxxxxxxxxxx", false),
                field("default_owner", "Default Owner / Org (optional)", "your-username", false),
            ],
            tools: vec![
                "github.whoami".into(),
                "github.repos".into(),
                "github.create_repo".into(),
                "github.issues".into(),
                "github.create_issue".into(),
                "github.prs".into(),
                "github.create_pr".into(),
                "github.comment".into(),
                "git.init_project".into(),
                "git.commit".into(),
            ],
        },
        NativePluginSpec {
            id: "live-browser".into(),
            name: "Shared Live Browser".into(),
            category: "Core".into(),
            description: "Human + Agent stealth Chromium split-pane with persistent login profile and visible live agent cursor.".into(),
            default_enabled: true,
            auth_kind: "builtin".into(),
            fallback_mode: None,
            fields: vec![],
            tools: vec![
                "browser.open".into(),
                "browser.open_profile".into(),
                "browser.snapshot".into(),
                "browser.cua".into(),
                "browser.screenshot".into(),
                "browser.eval".into(),
                "browser.close".into(),
            ],
        },
        NativePluginSpec {
            id: "canvas".into(),
            name: "Pages & Presentations (Canvas)".into(),
            category: "Productivity".into(),
            description: "Render interactive HTML pages, reports, diagrams, and slide decks directly in the split-pane beside the chat.".into(),
            default_enabled: true,
            auth_kind: "builtin".into(),
            fallback_mode: None,
            fields: vec![],
            tools: vec!["canvas.render".into()],
        },
        NativePluginSpec {
            id: "web-search".into(),
            name: "Web Search & Readability".into(),
            category: "Research".into(),
            description: "Live web search (Brave, Tavily, SearXNG, or DuckDuckGo) + pure-Rust Readability markdown extraction.".into(),
            default_enabled: true,
            auth_kind: "api_key_optional".into(),
            fallback_mode: Some("DuckDuckGo / SearXNG".into()),
            fields: vec![
                field("provider", "Search Backend (brave | tavily | searxng | ddg)", "ddg", false),
                field("api_key", "API Key (Brave / Tavily)", "BSA... or tvly-...", true),
                field("endpoint", "Custom SearXNG URL (optional)", "http://127.0.0.1:8080/search", false),
            ],
            tools: vec!["web.search".into(), "web.fetch".into(), "plugin.web_search".into()],
        },
        NativePluginSpec {
            id: "code-mode".into(),
            name: "Code Mode Sandbox (Rust)".into(),
            category: "Core".into(),
            description: "Cloudflare-style pure-Rust Rhai scripting sandbox that chains multiple tools in one zero-overhead turn.".into(),
            default_enabled: true,
            auth_kind: "builtin".into(),
            fallback_mode: None,
            fields: vec![],
            tools: vec!["codemode.search".into(), "codemode.execute".into()],
        },
        NativePluginSpec {
            id: "terminal".into(),
            name: "Terminal (PTY) & Workspace".into(),
            category: "Core".into(),
            description: "Persistent WebSocket-streamed VT100 PTY shell (vim/htop/ssh), file explorer, search, and diffs.".into(),
            default_enabled: true,
            auth_kind: "builtin".into(),
            fallback_mode: None,
            fields: vec![],
            tools: vec!["shell.open".into(), "shell.write".into(), "shell.read".into(), "fs.read".into(), "fs.edit".into()],
        },
        NativePluginSpec {
            id: "vault".into(),
            name: "Memory & Knowledge Vault".into(),
            category: "Core".into(),
            description: "Zero-SQLite pure-Rust BM25 + Knowledge Graph database with content-addressed versioning and Git remote sync.".into(),
            default_enabled: true,
            auth_kind: "builtin".into(),
            fallback_mode: None,
            fields: vec![],
            tools: vec!["vault.note".into(), "vault.search".into(), "vault.link".into(), "vault.graph".into(), "vault.sync".into()],
        },
        NativePluginSpec {
            id: "calendar".into(),
            name: "Calendar & iCal Feeds".into(),
            category: "Productivity".into(),
            description: "Read upcoming events from any iCal (.ics) or CalDAV calendar feed URL and schedule reminders.".into(),
            default_enabled: false,
            auth_kind: "url_or_token".into(),
            fallback_mode: Some("Local schedule".into()),
            fields: vec![
                field("ics_url", "iCal (.ics) Feed URL", "https://calendar.example.com/private.ics", true),
            ],
            tools: vec!["calendar.events".into()],
        },
        NativePluginSpec {
            id: "email".into(),
            name: "Email (Resend / JMAP)".into(),
            category: "Communication".into(),
            description: "Send transactional or reply emails natively via Resend REST API (approval-gated).".into(),
            default_enabled: false,
            auth_kind: "api_key".into(),
            fallback_mode: None,
            fields: vec![
                field("resend_api_key", "Resend API Key", "re_...", true),
                field("from_address", "Default From Address", "Agent <agent@example.com>", false),
            ],
            tools: vec!["email.send".into()],
        },
        NativePluginSpec {
            id: "slack".into(),
            name: "Slack".into(),
            category: "Communication".into(),
            description: "Post updates and read Slack channels via native Slack Web API or incoming webhook.".into(),
            default_enabled: false,
            auth_kind: "api_key".into(),
            fallback_mode: None,
            fields: vec![
                field("bot_token", "Slack Bot Token (xoxb-...)", "xoxb-...", true),
                field("webhook_url", "Incoming Webhook URL (optional)", "https://hooks.slack.com/services/...", true),
                field("default_channel", "Default Channel ID", "C01234567", false),
            ],
            tools: vec!["slack.post".into(), "slack.channels".into()],
        },
        NativePluginSpec {
            id: "discord".into(),
            name: "Discord".into(),
            category: "Communication".into(),
            description: "Send messages and notifications to Discord channels via native webhook.".into(),
            default_enabled: false,
            auth_kind: "webhook".into(),
            fallback_mode: None,
            fields: vec![
                field("webhook_url", "Discord Webhook URL", "https://discord.com/api/webhooks/...", true),
            ],
            tools: vec!["discord.send".into()],
        },
        NativePluginSpec {
            id: "telegram".into(),
            name: "Telegram Bot".into(),
            category: "Communication".into(),
            description: "Send and receive Telegram messages via native Telegram Bot API.".into(),
            default_enabled: false,
            auth_kind: "api_key".into(),
            fallback_mode: None,
            fields: vec![
                field("bot_token", "Bot Token", "123456:ABC-...", true),
                field("chat_id", "Default Chat ID", "123456789", false),
            ],
            tools: vec!["telegram.send".into()],
        },
        NativePluginSpec {
            id: "notion".into(),
            name: "Notion".into(),
            category: "Knowledge".into(),
            description: "Search and create Notion pages directly via Notion's REST API — no MCP bridge required.".into(),
            default_enabled: false,
            auth_kind: "api_key".into(),
            fallback_mode: None,
            fields: vec![
                field("api_key", "Notion Integration Secret", "ntn_... or secret_...", true),
                field("parent_page_id", "Default Parent Page ID (optional)", "xxxxxxxx-xxxx-...", false),
            ],
            tools: vec!["notion.search".into(), "notion.create_page".into()],
        },
        NativePluginSpec {
            id: "linear".into(),
            name: "Linear".into(),
            category: "Developer".into(),
            description: "List and create Linear engineering issues via native GraphQL API.".into(),
            default_enabled: false,
            auth_kind: "api_key".into(),
            fallback_mode: None,
            fields: vec![
                field("api_key", "Linear API Key", "lin_api_...", true),
                field("team_id", "Default Team ID (optional)", "TEAM-UUID", false),
            ],
            tools: vec!["linear.issues".into(), "linear.create_issue".into()],
        },
    ];
    list.extend(super::enterprise_plugins::enterprise_plugin_specs());
    list
}

impl NativePluginsConfig {
    /// Storage path inside `<data_dir>`.
    #[must_use]
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("native-plugins.json")
    }

    /// Load persisted config, filling defaults for built-in plugins.
    #[must_use]
    pub fn load(data_dir: &Path) -> Self {
        let path = Self::path(data_dir);
        let mut cfg = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default();
        for spec in builtin_plugin_catalog() {
            cfg.plugins
                .entry(spec.id)
                .or_insert_with(|| NativePluginEntry {
                    enabled: spec.default_enabled,
                    settings: BTreeMap::new(),
                    account: None,
                });
        }
        cfg
    }

    /// Save atomically with `0o600` permissions on Unix.
    pub fn save(&self, data_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| PrimeCortexError::Tool(format!("native plugins mkdir: {e}")))?;
        let path = Self::path(data_dir);
        let tmp = data_dir.join(format!("native-plugins.json.tmp.{}", std::process::id()));
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| PrimeCortexError::Tool(format!("native plugins serialize: {e}")))?;
        write_private_file(&tmp, body.as_bytes())?;
        std::fs::rename(&tmp, &path)
            .map_err(|e| PrimeCortexError::Tool(format!("native plugins rename: {e}")))?;
        Ok(())
    }

    /// Look up one setting value for a plugin, checking non-empty strings.
    #[must_use]
    pub fn get_setting(&self, plugin_id: &str, key: &str) -> Option<String> {
        self.plugins
            .get(plugin_id)
            .and_then(|e| e.settings.get(key))
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    /// True if the plugin is enabled.
    #[must_use]
    pub fn is_enabled(&self, plugin_id: &str) -> bool {
        self.plugins.get(plugin_id).is_some_and(|e| e.enabled)
    }

    /// Build sanitized UI views for every plugin in the catalog.
    #[must_use]
    pub fn views(&self) -> Vec<NativePluginView> {
        self.views_with_oauth(None)
    }

    /// Build sanitized UI views including OAuth 2.0 family & app-config status.
    #[must_use]
    pub fn views_with_oauth(&self, data_dir: Option<&Path>) -> Vec<NativePluginView> {
        let oauth_apps = data_dir.map(super::plugin_oauth::OAuthAppsConfig::load);
        builtin_plugin_catalog()
            .into_iter()
            .map(|spec| {
                let entry =
                    self.plugins
                        .get(&spec.id)
                        .cloned()
                        .unwrap_or_else(|| NativePluginEntry {
                            enabled: spec.default_enabled,
                            settings: BTreeMap::new(),
                            account: None,
                        });
                let configured_keys: Vec<String> = entry
                    .settings
                    .iter()
                    .filter(|(_, v)| !v.trim().is_empty())
                    .map(|(k, _)| k.clone())
                    .collect();
                let mut public_settings = BTreeMap::new();
                for f in &spec.fields {
                    if !f.secret
                        && let Some(val) = entry.settings.get(&f.key)
                    {
                        public_settings.insert(f.key.clone(), val.clone());
                    }
                }
                let oauth_spec = super::plugin_oauth::oauth_family_for(&spec.id);
                let oauth_app_configured = oauth_spec.is_some_and(|os| {
                    oauth_apps
                        .as_ref()
                        .and_then(|apps| apps.resolve(os))
                        .is_some()
                });
                let auth_method = entry.settings.get("auth_method").cloned();
                let is_oauth = auth_method.as_deref() == Some("oauth2");
                let has_secret_or_cfg = !configured_keys.is_empty();
                let (connected, status_label) = if spec.auth_kind == "builtin" {
                    (
                        entry.enabled,
                        if entry.enabled {
                            "Active".into()
                        } else {
                            "Disabled".into()
                        },
                    )
                } else if spec.id == "github" {
                    if entry
                        .settings
                        .get("token")
                        .is_some_and(|t| !t.trim().is_empty())
                    {
                        let who = entry
                            .account
                            .as_deref()
                            .map(|u| format!("GitHub @{u}"))
                            .unwrap_or_else(|| {
                                if is_oauth {
                                    "Connected via OAuth".into()
                                } else {
                                    "GitHub Connected".into()
                                }
                            });
                        (true, who)
                    } else {
                        (false, "Local Git (offline)".into())
                    }
                } else if has_secret_or_cfg {
                    (
                        true,
                        if is_oauth {
                            "Connected via OAuth".into()
                        } else {
                            "Connected".into()
                        },
                    )
                } else if let Some(fb) = &spec.fallback_mode {
                    (entry.enabled, fb.clone())
                } else {
                    (false, "Not connected".into())
                };
                NativePluginView {
                    id: spec.id,
                    name: spec.name,
                    category: spec.category,
                    description: spec.description,
                    enabled: entry.enabled,
                    connected,
                    status_label,
                    auth_kind: spec.auth_kind,
                    fallback_mode: spec.fallback_mode,
                    account: entry.account,
                    fields: spec.fields,
                    configured_keys,
                    public_settings,
                    tools: spec.tools,
                    oauth_family: oauth_spec.map(|o| o.family.to_owned()),
                    oauth_label: oauth_spec.map(|o| o.button_label.to_owned()),
                    oauth_console_url: oauth_spec.map(|o| o.console_url.to_owned()),
                    oauth_app_configured,
                    auth_method,
                }
            })
            .collect()
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| PrimeCortexError::Tool(format!("native plugins open: {e}")))?;
        f.write_all(bytes)
            .map_err(|e| PrimeCortexError::Tool(format!("native plugins write: {e}")))?;
        f.sync_all()
            .map_err(|e| PrimeCortexError::Tool(format!("native plugins sync: {e}")))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
            .map_err(|e| PrimeCortexError::Tool(format!("native plugins write: {e}")))
    }
}

/// Validate a GitHub token against `GET https://api.github.com/user` and return the username.
pub async fn verify_github_token(token: &str) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent("primecortex-native-github/0.1")
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("github http client: {e}")))?;
    let resp = client
        .get("https://api.github.com/user")
        .header("Authorization", format!("Bearer {}", token.trim()))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("github verify request: {e}")))?;
    if !resp.status().is_success() {
        return Err(PrimeCortexError::Tool(format!(
            "github auth failed (HTTP {})",
            resp.status().as_u16()
        )));
    }
    let val: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("github parse user: {e}")))?;
    let login = val
        .get("login")
        .and_then(|v| v.as_str())
        .unwrap_or("authenticated")
        .to_owned();
    Ok(login)
}

/// Start GitHub OAuth Device Flow (`POST https://github.com/login/device/code`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubDeviceStart {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

pub async fn start_github_device_flow(client_id: &str) -> Result<GithubDeviceStart> {
    let cid = client_id.trim();
    if cid.is_empty() {
        return Err(PrimeCortexError::InvalidInput(
            "Provide a GitHub OAuth App Client ID or paste a Personal Access Token directly."
                .into(),
        ));
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("primecortex-native-github/0.1")
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("github device client: {e}")))?;
    let resp = client
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .form(&[("client_id", cid), ("scope", "repo read:user")])
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("github device request: {e}")))?;
    let val: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("github device json: {e}")))?;
    if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
        return Err(PrimeCortexError::Tool(format!(
            "github device flow error: {err}"
        )));
    }
    Ok(GithubDeviceStart {
        device_code: val["device_code"].as_str().unwrap_or_default().to_owned(),
        user_code: val["user_code"].as_str().unwrap_or_default().to_owned(),
        verification_uri: val["verification_uri"]
            .as_str()
            .unwrap_or("https://github.com/login/device")
            .to_owned(),
        expires_in: val["expires_in"].as_u64().unwrap_or(900),
        interval: val["interval"].as_u64().unwrap_or(5),
    })
}

/// Poll GitHub OAuth Device Flow once; returns `Ok(Some(token))` once authorized or `Ok(None)` if pending.
pub async fn poll_github_device_flow(client_id: &str, device_code: &str) -> Result<Option<String>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("primecortex-native-github/0.1")
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("github poll client: {e}")))?;
    let resp = client
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", client_id.trim()),
            ("device_code", device_code.trim()),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ])
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("github poll request: {e}")))?;
    let val: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("github poll json: {e}")))?;
    if let Some(tok) = val
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(tok.to_owned()));
    }
    match val.get("error").and_then(|v| v.as_str()) {
        Some("authorization_pending" | "slow_down") => Ok(None),
        Some(other) => Err(PrimeCortexError::Tool(format!(
            "github device poll: {other}"
        ))),
        None => Ok(None),
    }
}

/// Register all enabled native plugin tools into a `ToolRegistry`.
pub fn register_native_plugin_tools(registry: &mut ToolRegistry, data_dir: &Path) {
    let dir = Arc::new(data_dir.to_path_buf());
    let cfg = NativePluginsConfig::load(data_dir);

    // GitHub native tools + Local Git project tools (always available when github plugin is enabled)
    if cfg.is_enabled("github") {
        registry.register(Arc::new(GithubApiTool {
            data_dir: Arc::clone(&dir),
            op: GithubOp::Whoami,
        }));
        registry.register(Arc::new(GithubApiTool {
            data_dir: Arc::clone(&dir),
            op: GithubOp::Repos,
        }));
        registry.register(Arc::new(GithubApiTool {
            data_dir: Arc::clone(&dir),
            op: GithubOp::CreateRepo,
        }));
        registry.register(Arc::new(GithubApiTool {
            data_dir: Arc::clone(&dir),
            op: GithubOp::Issues,
        }));
        registry.register(Arc::new(GithubApiTool {
            data_dir: Arc::clone(&dir),
            op: GithubOp::CreateIssue,
        }));
        registry.register(Arc::new(GithubApiTool {
            data_dir: Arc::clone(&dir),
            op: GithubOp::Prs,
        }));
        registry.register(Arc::new(GithubApiTool {
            data_dir: Arc::clone(&dir),
            op: GithubOp::CreatePr,
        }));
        registry.register(Arc::new(GithubApiTool {
            data_dir: Arc::clone(&dir),
            op: GithubOp::Comment,
        }));
        registry.register(Arc::new(GitInitProjectTool));
        registry.register(Arc::new(GitCommitTool));
    }

    if cfg.is_enabled("canvas") {
        registry.register(Arc::new(CanvasRenderTool));
    }
    if cfg.is_enabled("web-search") {
        registry.register(Arc::new(PluginWebSearchTool {
            data_dir: Arc::clone(&dir),
        }));
    }
    if cfg.is_enabled("calendar") {
        registry.register(Arc::new(CalendarEventsTool {
            data_dir: Arc::clone(&dir),
        }));
    }
    if cfg.is_enabled("email") {
        registry.register(Arc::new(EmailSendTool {
            data_dir: Arc::clone(&dir),
        }));
    }
    if cfg.is_enabled("slack") {
        registry.register(Arc::new(SlackPostTool {
            data_dir: Arc::clone(&dir),
        }));
    }
    if cfg.is_enabled("discord") {
        registry.register(Arc::new(DiscordSendTool {
            data_dir: Arc::clone(&dir),
        }));
    }
    if cfg.is_enabled("telegram") {
        registry.register(Arc::new(TelegramSendTool {
            data_dir: Arc::clone(&dir),
        }));
    }
    if cfg.is_enabled("notion") {
        registry.register(Arc::new(NotionTool {
            data_dir: Arc::clone(&dir),
            create: false,
        }));
        registry.register(Arc::new(NotionTool {
            data_dir: Arc::clone(&dir),
            create: true,
        }));
    }
    if cfg.is_enabled("linear") {
        registry.register(Arc::new(LinearTool {
            data_dir: Arc::clone(&dir),
            create: false,
        }));
        registry.register(Arc::new(LinearTool {
            data_dir: Arc::clone(&dir),
            create: true,
        }));
    }

    // Register all enabled Top-50 Enterprise Pure-Rust plugins.
    super::enterprise_plugins::register_enterprise_plugin_tools(registry, &cfg, &dir);
}

// ---------------------------------------------------------------------------
// Native GitHub REST API Tools (Zero MCP!) + Local Git Fallback Tools
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum GithubOp {
    Whoami,
    Repos,
    CreateRepo,
    Issues,
    CreateIssue,
    Prs,
    CreatePr,
    Comment,
}

struct GithubApiTool {
    data_dir: Arc<PathBuf>,
    op: GithubOp,
}

/// Percent-encode one URL path segment (unreserved bytes pass through).
fn pct_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Validate a model-supplied `owner/repo` slug: exactly one `/`, no
/// traversal/whitespace/query/percent tricks in either segment.
/// Returns the percent-encoded `/repos/<owner>/<repo>` path prefix
/// plus `suffix` (a caller-built `/issues?...` tail whose own values
/// have been validated separately).
fn github_repo_path(repo: &str, suffix: &str) -> Result<String> {
    let repo = repo.trim();
    let invalid = || {
        PrimeCortexError::InvalidInput(format!(
            "github: `repo` must be an owner/repo slug (got {repo:?})"
        ))
    };
    let (owner, name) = repo.split_once('/').ok_or_else(invalid)?;
    if name.contains('/')
        || owner.is_empty()
        || name.is_empty()
        || owner == "."
        || owner == ".."
        || name == "."
        || name == ".."
    {
        return Err(invalid());
    }
    let bad = |s: &str| {
        s.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%')
        })
    };
    if bad(owner) || bad(name) {
        return Err(invalid());
    }
    Ok(format!(
        "/repos/{}/{}{suffix}",
        pct_encode_segment(owner),
        pct_encode_segment(name)
    ))
}

/// Allowlist the GitHub `state` filter (`open` | `closed` | `all`) so a
/// model-supplied value can never inject extra query parameters.
fn validate_github_state(state: &str) -> Result<&'static str> {
    match state.trim().to_ascii_lowercase().as_str() {
        "open" => Ok("open"),
        "closed" => Ok("closed"),
        "all" => Ok("all"),
        _ => Err(PrimeCortexError::InvalidInput(format!(
            "github: invalid `state` {state:?} (expected open, closed, or all)"
        ))),
    }
}

impl GithubApiTool {
    fn load_token(&self) -> Result<String> {
        let cfg = NativePluginsConfig::load(&self.data_dir);
        cfg.get_setting("github", "token").ok_or_else(|| {
            PrimeCortexError::Unsupported(
                "GitHub plugin is running in Local-Git mode (not signed in). Sign in under Plugins -> GitHub & Local Git, or use git.init_project / git.commit for local repositories."
                    .into(),
            )
        })
    }

    /// Token for API calls, routed through the OAuth refresh path so an
    /// OAuth-connected GitHub account does not die at first expiry
    /// (EXT-13). Falls back to the stored token when no refresh applies
    /// (PAT mode, or OAuth without a refresh token).
    async fn resolved_token(&self) -> Result<String> {
        if let Some(fresh) =
            super::plugin_oauth::ensure_fresh_oauth_token(&self.data_dir, "github").await
        {
            return Ok(fresh);
        }
        self.load_token()
    }

    async fn api_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let token = self.resolved_token().await?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("primecortex-native-github/0.1")
            .build()
            .map_err(|e| PrimeCortexError::Tool(format!("github http: {e}")))?;
        let url = format!("https://api.github.com{path}");
        let mut req = client
            .request(method, &url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("github api request: {e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("github api read: {e}")))?;
        let val: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "raw": text }));
        if !status.is_success() {
            return Err(PrimeCortexError::Tool(format!(
                "github API HTTP {}: {}",
                status.as_u16(),
                val.get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("request failed")
            )));
        }
        Ok(val)
    }
}

#[async_trait]
impl Tool for GithubApiTool {
    fn definition(&self) -> ToolDefinition {
        match self.op {
            GithubOp::Whoami => ToolDefinition {
                name: "github.whoami".into(),
                description: "Return the signed-in GitHub account (or report Local-Git mode if not signed in).".into(),
                parameters: serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
                requires_approval: false,
                mutates: false,
            },
            GithubOp::Repos => ToolDefinition {
                name: "github.repos".into(),
                description: "List repositories for the signed-in GitHub user (native Rust REST, no MCP).".into(),
                parameters: serde_json::json!({"type":"object","properties":{"limit":{"type":"integer"}},"additionalProperties":false}),
                requires_approval: false,
                mutates: false,
            },
            GithubOp::CreateRepo => ToolDefinition {
                name: "github.create_repo".into(),
                description: "Create a new GitHub repository natively via GitHub REST API.".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{
                        "name":{"type":"string"},
                        "description":{"type":"string"},
                        "private":{"type":"boolean"}
                    },
                    "required":["name"],
                    "additionalProperties":false
                }),
                requires_approval: true,
                mutates: true,
            },
            GithubOp::Issues => ToolDefinition {
                name: "github.issues".into(),
                description: "List open issues for `owner/repo` via native GitHub REST API.".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"repo":{"type":"string","description":"owner/repo"},"state":{"type":"string"}},
                    "required":["repo"],
                    "additionalProperties":false
                }),
                requires_approval: false,
                mutates: false,
            },
            GithubOp::CreateIssue => ToolDefinition {
                name: "github.create_issue".into(),
                description: "Create a GitHub issue in `owner/repo` natively.".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"repo":{"type":"string"},"title":{"type":"string"},"body":{"type":"string"}},
                    "required":["repo","title"],
                    "additionalProperties":false
                }),
                requires_approval: true,
                mutates: true,
            },
            GithubOp::Prs => ToolDefinition {
                name: "github.prs".into(),
                description: "List pull requests for `owner/repo` via native GitHub REST API.".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"repo":{"type":"string"},"state":{"type":"string"}},
                    "required":["repo"],
                    "additionalProperties":false
                }),
                requires_approval: false,
                mutates: false,
            },
            GithubOp::CreatePr => ToolDefinition {
                name: "github.create_pr".into(),
                description: "Open a pull request in `owner/repo` via native GitHub REST API.".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"repo":{"type":"string"},"title":{"type":"string"},"head":{"type":"string"},"base":{"type":"string"},"body":{"type":"string"}},
                    "required":["repo","title","head","base"],
                    "additionalProperties":false
                }),
                requires_approval: true,
                mutates: true,
            },
            GithubOp::Comment => ToolDefinition {
                name: "github.comment".into(),
                description: "Add a comment to a GitHub issue or PR (`owner/repo`, `number`, `body`).".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"repo":{"type":"string"},"number":{"type":"integer"},"body":{"type":"string"}},
                    "required":["repo","number","body"],
                    "additionalProperties":false
                }),
                requires_approval: true,
                mutates: true,
            },
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        match self.op {
            GithubOp::Whoami => {
                let cfg = NativePluginsConfig::load(&self.data_dir);
                if cfg.get_setting("github", "token").is_none() {
                    return Ok(ToolOutput::ok(serde_json::json!({
                        "mode": "local_git",
                        "signed_in": false,
                        "hint": "Not signed into GitHub. Using local Git for projects; sign in under Plugins -> GitHub & Local Git to enable remote GitHub API."
                    })));
                }
                let u = self
                    .api_request(reqwest::Method::GET, "/user", None)
                    .await?;
                Ok(ToolOutput::ok(serde_json::json!({
                    "mode": "github",
                    "signed_in": true,
                    "login": u["login"],
                    "name": u["name"],
                    "html_url": u["html_url"],
                })))
            }
            GithubOp::Repos => {
                let lim = optional_usize(&arguments, "limit")?
                    .unwrap_or(20)
                    .clamp(1, 100);
                let arr = self
                    .api_request(
                        reqwest::Method::GET,
                        &format!("/user/repos?sort=updated&per_page={lim}"),
                        None,
                    )
                    .await?;
                let repos: Vec<serde_json::Value> = arr
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|r| {
                        serde_json::json!({
                            "full_name": r["full_name"],
                            "private": r["private"],
                            "default_branch": r["default_branch"],
                            "html_url": r["html_url"],
                            "description": r["description"],
                        })
                    })
                    .collect();
                Ok(ToolOutput::ok(serde_json::json!({ "repos": repos })))
            }
            GithubOp::CreateRepo => {
                let name = required_string(&arguments, "name")?;
                let description = optional_string(&arguments, "description")?.unwrap_or_default();
                let private = arguments
                    .get("private")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let res = self
                    .api_request(
                        reqwest::Method::POST,
                        "/user/repos",
                        Some(serde_json::json!({
                            "name": name,
                            "description": description,
                            "private": private,
                        })),
                    )
                    .await?;
                Ok(ToolOutput::ok(serde_json::json!({
                    "full_name": res["full_name"],
                    "clone_url": res["clone_url"],
                    "html_url": res["html_url"],
                })))
            }
            GithubOp::Issues => {
                let repo = required_string(&arguments, "repo")?;
                let state_raw =
                    optional_string(&arguments, "state")?.unwrap_or_else(|| "open".into());
                let state = validate_github_state(&state_raw)?;
                let path = github_repo_path(&repo, &format!("/issues?state={state}&per_page=25"))?;
                let arr = self.api_request(reqwest::Method::GET, &path, None).await?;
                let items: Vec<serde_json::Value> = arr
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|i| i.get("pull_request").is_none())
                    .map(|i| {
                        serde_json::json!({
                            "number": i["number"],
                            "title": i["title"],
                            "state": i["state"],
                            "html_url": i["html_url"],
                        })
                    })
                    .collect();
                Ok(ToolOutput::ok(serde_json::json!({ "issues": items })))
            }
            GithubOp::CreateIssue => {
                let repo = required_string(&arguments, "repo")?;
                let title = required_string(&arguments, "title")?;
                let body = optional_string(&arguments, "body")?.unwrap_or_default();
                let path = github_repo_path(&repo, "/issues")?;
                let res = self
                    .api_request(
                        reqwest::Method::POST,
                        &path,
                        Some(serde_json::json!({"title": title, "body": body})),
                    )
                    .await?;
                Ok(ToolOutput::ok(serde_json::json!({
                    "number": res["number"],
                    "html_url": res["html_url"],
                })))
            }
            GithubOp::Prs => {
                let repo = required_string(&arguments, "repo")?;
                let state_raw =
                    optional_string(&arguments, "state")?.unwrap_or_else(|| "open".into());
                let state = validate_github_state(&state_raw)?;
                let path = github_repo_path(&repo, &format!("/pulls?state={state}&per_page=25"))?;
                let arr = self.api_request(reqwest::Method::GET, &path, None).await?;
                let prs: Vec<serde_json::Value> = arr
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| {
                        serde_json::json!({
                            "number": p["number"],
                            "title": p["title"],
                            "state": p["state"],
                            "head": p.pointer("/head/ref"),
                            "base": p.pointer("/base/ref"),
                            "html_url": p["html_url"],
                        })
                    })
                    .collect();
                Ok(ToolOutput::ok(serde_json::json!({ "prs": prs })))
            }
            GithubOp::CreatePr => {
                let repo = required_string(&arguments, "repo")?;
                let title = required_string(&arguments, "title")?;
                let head = required_string(&arguments, "head")?;
                let base = required_string(&arguments, "base")?;
                let body = optional_string(&arguments, "body")?.unwrap_or_default();
                let path = github_repo_path(&repo, "/pulls")?;
                let res = self
                    .api_request(
                        reqwest::Method::POST,
                        &path,
                        Some(serde_json::json!({"title": title, "head": head, "base": base, "body": body})),
                    )
                    .await?;
                Ok(ToolOutput::ok(serde_json::json!({
                    "number": res["number"],
                    "html_url": res["html_url"],
                })))
            }
            GithubOp::Comment => {
                let repo = required_string(&arguments, "repo")?;
                let number = arguments
                    .get("number")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| PrimeCortexError::InvalidInput("missing number".into()))?;
                let body = required_string(&arguments, "body")?;
                let path = github_repo_path(&repo, &format!("/issues/{number}/comments"))?;
                let res = self
                    .api_request(
                        reqwest::Method::POST,
                        &path,
                        Some(serde_json::json!({"body": body})),
                    )
                    .await?;
                Ok(ToolOutput::ok(serde_json::json!({
                    "id": res["id"],
                    "html_url": res["html_url"],
                })))
            }
        }
    }
}

/// `git.init_project` — Local Git project fallback when the user stays offline / without GitHub.
struct GitInitProjectTool;

#[async_trait]
impl Tool for GitInitProjectTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "git.init_project".into(),
            description: "Initialize a self-contained local Git repository inside the workspace (used automatically when staying local without GitHub).".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{"path":{"type":"string","description":"Workspace-relative folder name (default: '.')"}},
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let rel = optional_string(&arguments, "path")?.unwrap_or_else(|| ".".into());
        let dir = resolve_confined(&ctx.cwd, &rel)?;
        std::fs::create_dir_all(&dir)
            .map_err(|e| PrimeCortexError::Tool(format!("git.init_project mkdir: {e}")))?;
        let out = Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&dir)
            .output()
            .map_err(|e| PrimeCortexError::Tool(format!("git init failed: {e}")))?;
        if !out.status.success() {
            return Err(PrimeCortexError::Tool(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ));
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "path": dir.to_string_lossy(),
            "branch": "main",
            "mode": "local_git",
        })))
    }
}

/// Run `git <args>` in `dir`, returning stdout; a non-zero exit is an error
/// carrying git's stderr (trimmed).
fn git_stdout(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| PrimeCortexError::Tool(format!("git {args:?} spawn: {e}")))?;
    if !out.status.success() {
        return Err(PrimeCortexError::Tool(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// File-name shapes that must never enter git history via `git.commit`.
fn staged_filename_looks_secret(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    name.starts_with(".env")
        || matches!(
            name.as_str(),
            "id_rsa" | "id_ed25519" | "id_dsa" | "id_ecdsa" | ".netrc" | ".npmrc"
        )
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.ends_with(".p12")
        || name.ends_with(".pfx")
        || name.contains("credential")
        || name.contains("secret")
        || name.starts_with("credentials")
}

/// Content shapes that look like a credential assignment or a raw token
/// on an added (`+`) diff line. Deliberately narrow (assignment-shaped)
/// so ordinary prose/code mentioning these words is not refused.
fn added_line_looks_secret(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("begin ") && lower.contains("private key") {
        return true;
    }
    for shape in ["ghp_", "github_pat_", "sk-ant-", "xoxb-", "xoxp-"] {
        if lower.contains(shape) {
            return true;
        }
    }
    for keyword in [
        "api_key",
        "apikey",
        "api_secret",
        "client_secret",
        "access_token",
        "refresh_token",
        "password",
        "passwd",
        "secret_key",
    ] {
        if let Some(pos) = lower.find(keyword) {
            // SAFETY-UTF8: `pos + keyword.len()` crosses the ASCII keyword
            // matched by `find` in `lower` (ASCII-lowercase copy).
            #[allow(clippy::string_slice)]
            let rest = &lower[pos + keyword.len()..];
            if let Some(eq) = rest.find(['=', ':']) {
                // SAFETY-UTF8: `eq + 1` crosses the ASCII `=`/`:`.
                #[allow(clippy::string_slice)]
                let value = rest[eq + 1..]
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'' || c == '`')
                    .trim();
                if value.len() >= 8
                    && !value.starts_with('<')
                    && !value.starts_with("your_")
                    && !value.starts_with("xxx")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Inspect the index: secret-shaped file names plus credential-shaped
/// added lines in the staged diff. Returns human-readable offenders.
fn staged_secret_offenders(dir: &Path) -> Result<Vec<String>> {
    let mut offenders = Vec::new();
    let names = git_stdout(dir, &["diff", "--cached", "--name-only"])?;
    for path in names.lines().filter(|l| !l.trim().is_empty()) {
        if staged_filename_looks_secret(path) {
            offenders.push(format!("{path} (secret-shaped file name)"));
        }
    }
    let diff = git_stdout(dir, &["diff", "--cached", "--unified=0"])?;
    let mut current_file = String::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            current_file = rest.trim().to_owned();
        } else if line.starts_with('+')
            && !line.starts_with("+++")
            // SAFETY-UTF8: `+` is ASCII, so byte 1 is a boundary.
            && added_line_looks_secret({
                #[allow(clippy::string_slice)]
                &line[1..]
            })
            && !offenders.iter().any(|o| o.starts_with(&current_file))
        {
            offenders.push(format!("{current_file} (credential-shaped added line)"));
        }
    }
    Ok(offenders)
}

/// `git.commit` — Stage & commit locally without requiring GitHub.
struct GitCommitTool;

#[async_trait]
impl Tool for GitCommitTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "git.commit".into(),
            description: "Stage tracked changes (or an explicit file list) and create a local Git commit. New untracked files are never staged implicitly, and staged diffs that look like secrets are refused."
                .into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{
                    "message":{"type":"string"},
                    "path":{"type":"string","description":"Optional subdir (default '.')"},
                    "files":{"type":"array","items":{"type":"string"},"description":"Optional explicit repo-relative files to stage; default stages tracked modifications only"}
                },
                "required":["message"],
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let msg = required_string(&arguments, "message")?;
        let rel = optional_string(&arguments, "path")?.unwrap_or_else(|| ".".into());
        let dir = resolve_confined(&ctx.cwd, &rel)?;
        // Stage tracked modifications only (`git add -u`) unless the caller
        // named explicit files — never `add -A`, which sweeps untracked
        // secret files (`.env.local`, credential JSONs) into history.
        let mut files: Vec<String> = Vec::new();
        if let Some(arr) = arguments.get("files").and_then(|v| v.as_array()) {
            for item in arr {
                let f = item.as_str().ok_or_else(|| {
                    PrimeCortexError::InvalidInput("git.commit: `files` must be strings".into())
                })?;
                // Validate confinement; the staged pathspec stays repo-relative.
                let dir_str = dir.to_string_lossy().into_owned();
                resolve_confined(&dir_str, f)?;
                if Path::new(f).is_absolute() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "git.commit: `files` entries must be repo-relative (got {f:?})"
                    )));
                }
                files.push(f.to_owned());
            }
        }
        if files.is_empty() {
            git_stdout(&dir, &["add", "-u"])?;
        } else {
            let mut args: Vec<&str> = vec!["add", "--"];
            args.extend(files.iter().map(String::as_str));
            git_stdout(&dir, &args)?;
        }
        // Refuse credential-shaped staged content (including anything
        // staged earlier by other means) before it can enter history.
        let offenders = staged_secret_offenders(&dir)?;
        if !offenders.is_empty() {
            // Unstage everything so a later plain commit cannot pick the
            // secret up by accident; working-tree files are untouched.
            let _ = Command::new("git").arg("reset").current_dir(&dir).output();
            return Err(PrimeCortexError::Tool(format!(
                "git.commit refused: staged changes look like secrets ({}); \
                 nothing was committed and the index was unstaged",
                offenders.join("; ")
            )));
        }
        let commit = Command::new("git")
            .args([
                "-c",
                "user.name=PrimeCortex",
                "-c",
                "user.email=agent@local",
                "commit",
                "-m",
                &msg,
            ])
            .current_dir(&dir)
            .output()
            .map_err(|e| PrimeCortexError::Tool(format!("git commit: {e}")))?;
        if !commit.status.success() {
            return Err(PrimeCortexError::Tool(
                String::from_utf8_lossy(&commit.stderr).trim().to_owned(),
            ));
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "committed": true,
            "summary": String::from_utf8_lossy(&commit.stdout).trim(),
        })))
    }
}

// ---------------------------------------------------------------------------
// Canvas (Pages & Presentations in the right-hand Split Pane)
// ---------------------------------------------------------------------------

struct CanvasRenderTool;

#[async_trait]
impl Tool for CanvasRenderTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "canvas.render".into(),
            description: "Render an interactive HTML page, report, or slide presentation into the right-hand Split Pane beside the chat.".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{
                    "title":{"type":"string"},
                    "kind":{"type":"string","enum":["page","presentation","diagram"]},
                    "html":{"type":"string","description":"Self-contained HTML document to render."}
                },
                "required":["title","html"],
                "additionalProperties":false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let title = required_string(&arguments, "title")?;
        let kind = optional_string(&arguments, "kind")?.unwrap_or_else(|| "page".into());
        let html = required_string(&arguments, "html")?;
        let art = upsert_canvas_artifact(&title, &kind, &html);
        Ok(ToolOutput::ok(serde_json::json!({
            "id": art.id,
            "title": art.title,
            "kind": art.kind,
            "status": "rendered_in_split_pane",
        })))
    }
}

// ---------------------------------------------------------------------------
// Native Web Search Plugin (Brave / Tavily / SearXNG / DuckDuckGo)
// ---------------------------------------------------------------------------

struct PluginWebSearchTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for PluginWebSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "plugin.web_search".into(),
            description: "Search the web using the configured native Web Search plugin (Brave, Tavily, SearXNG, or DuckDuckGo).".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{"query":{"type":"string"},"limit":{"type":"integer"}},
                "required":["query"],
                "additionalProperties":false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let query = required_string(&arguments, "query")?;
        let limit = optional_usize(&arguments, "limit")?
            .unwrap_or(5)
            .clamp(1, 20);
        let cfg = NativePluginsConfig::load(&self.data_dir);
        let provider = cfg
            .get_setting("web-search", "provider")
            .unwrap_or_else(|| "ddg".into())
            .to_ascii_lowercase();
        let api_key = cfg.get_setting("web-search", "api_key");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("primecortex-search/0.1")
            .build()
            .map_err(|e| PrimeCortexError::Tool(format!("search client: {e}")))?;

        let endpoint = cfg.get_setting("web-search", "endpoint");

        if provider == "searxng" {
            let Some(ep) = endpoint.filter(|s| !s.trim().is_empty()) else {
                return Err(PrimeCortexError::Unsupported(
                    "Web Search provider is SearXNG but no SearXNG endpoint is configured; \
                     set the endpoint under Plugins -> Web Search."
                        .into(),
                ));
            };
            let root = ep.trim().trim_end_matches('/');
            let url = if root.ends_with("/search") {
                root.to_owned()
            } else {
                format!("{root}/search")
            };
            let resp = client
                .get(&url)
                .query(&[("q", query.as_str()), ("format", "json")])
                .send()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("searxng search: {e}")))?;
            let status = resp.status().as_u16();
            if !(200..300).contains(&status) {
                return Err(PrimeCortexError::Tool(format!(
                    "searxng search HTTP {status}"
                )));
            }
            let val: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("searxng json: {e}")))?;
            let results: Vec<serde_json::Value> = val
                .get("results")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .take(limit)
                .map(|r| {
                    serde_json::json!({
                        "title": r["title"],
                        "url": r["url"],
                        "snippet": r["content"],
                    })
                })
                .collect();
            return Ok(ToolOutput::ok(
                serde_json::json!({ "provider": "searxng", "results": results }),
            ));
        }

        if (provider == "brave" || provider == "tavily") && api_key.is_none() {
            return Err(PrimeCortexError::Unsupported(format!(
                "Web Search provider `{provider}` requires an API key; \
                 configure one under Plugins -> Web Search (not falling back to another backend)"
            )));
        }
        if !matches!(provider.as_str(), "brave" | "tavily" | "ddg" | "duckduckgo") {
            return Err(PrimeCortexError::Unsupported(format!(
                "unknown Web Search provider `{provider}` (expected brave, tavily, searxng, or ddg)"
            )));
        }

        if provider == "brave"
            && let Some(key) = api_key
        {
            let val: serde_json::Value = client
                .get("https://api.search.brave.com/res/v1/web/search")
                .header("X-Subscription-Token", key)
                .query(&[("q", query.as_str()), ("count", &limit.to_string())])
                .send()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("brave search: {e}")))?
                .json()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("brave json: {e}")))?;
            let results: Vec<serde_json::Value> = val
                .pointer("/web/results")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .take(limit)
                .map(|r| {
                    serde_json::json!({
                        "title": r["title"],
                        "url": r["url"],
                        "snippet": r["description"],
                    })
                })
                .collect();
            return Ok(ToolOutput::ok(
                serde_json::json!({ "provider": "brave", "results": results }),
            ));
        }

        if provider == "tavily"
            && let Some(key) = api_key
        {
            let val: serde_json::Value = client
                .post("https://api.tavily.com/search")
                .json(&serde_json::json!({
                    "api_key": key,
                    "query": query,
                    "max_results": limit,
                }))
                .send()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("tavily search: {e}")))?
                .json()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("tavily json: {e}")))?;
            return Ok(ToolOutput::ok(serde_json::json!({
                "provider": "tavily",
                "results": val["results"],
            })));
        }

        // DuckDuckGo Instant Answer JSON fallback (keyless)
        let val: serde_json::Value = client
            .get("https://api.duckduckgo.com/")
            .query(&[
                ("q", query.as_str()),
                ("format", "json"),
                ("no_html", "1"),
                ("skip_disambig", "1"),
            ])
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("ddg search: {e}")))?
            .json()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("ddg json: {e}")))?;
        let mut results = Vec::new();
        if let Some(abs) = val
            .get("AbstractText")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            results.push(serde_json::json!({
                "title": val["Heading"],
                "url": val["AbstractURL"],
                "snippet": abs,
            }));
        }
        if let Some(topics) = val.get("RelatedTopics").and_then(|v| v.as_array()) {
            for t in topics.iter().take(limit) {
                if let (Some(txt), Some(url)) = (
                    t.get("Text").and_then(|v| v.as_str()),
                    t.get("FirstURL").and_then(|v| v.as_str()),
                ) {
                    results.push(serde_json::json!({"title": txt, "url": url, "snippet": txt}));
                }
            }
        }
        Ok(ToolOutput::ok(
            serde_json::json!({ "provider": "ddg", "results": results }),
        ))
    }
}

// ---------------------------------------------------------------------------
// Calendar (iCal .ics Feed Parser)
// ---------------------------------------------------------------------------

struct CalendarEventsTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for CalendarEventsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "calendar.events".into(),
            description: "List events parsed from the configured iCal (.ics) feed URL.".into(),
            parameters: serde_json::json!({"type":"object","properties":{"limit":{"type":"integer"}},"additionalProperties":false}),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let limit = optional_usize(&arguments, "limit")?
            .unwrap_or(20)
            .clamp(1, 100);
        let cfg = NativePluginsConfig::load(&self.data_dir);
        let Some(url) = cfg.get_setting("calendar", "ics_url") else {
            return Err(PrimeCortexError::Unsupported(
                "Configure an iCal (.ics) feed URL under Plugins -> Calendar & iCal Feeds.".into(),
            ));
        };
        let body = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| PrimeCortexError::Tool(format!("calendar http: {e}")))?
            .get(&url)
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("calendar fetch: {e}")))?
            .text()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("calendar read: {e}")))?;
        let events = parse_ics_events(&body, limit);
        Ok(ToolOutput::ok(serde_json::json!({ "events": events })))
    }
}

/// Minimal pure-Rust iCalendar `VEVENT` parser.
#[must_use]
pub fn parse_ics_events(ics: &str, limit: usize) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut in_event = false;
    let mut summary = String::new();
    let mut dtstart = String::new();
    let mut location = String::new();
    for raw in ics.lines() {
        let line = raw.trim();
        if line == "BEGIN:VEVENT" {
            in_event = true;
            summary.clear();
            dtstart.clear();
            location.clear();
        } else if line == "END:VEVENT" && in_event {
            in_event = false;
            out.push(serde_json::json!({
                "summary": summary,
                "start": dtstart,
                "location": location,
            }));
            if out.len() >= limit {
                break;
            }
        } else if in_event {
            if let Some(v) = line.strip_prefix("SUMMARY:") {
                summary = v.to_owned();
            } else if let Some((_, v)) = line.split_once(':') {
                if line.starts_with("DTSTART") {
                    dtstart = v.to_owned();
                } else if line.starts_with("LOCATION") {
                    location = v.to_owned();
                }
            }
        }
    }
    out
}

/// Shared timeout for native-plugin HTTP clients (EXT-17): every outbound
/// call is time-bounded so a stalled endpoint cannot hang the agent turn.
const NATIVE_HTTP_TIMEOUT: Duration = Duration::from_secs(20);

fn native_http_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("native plugin http client: {e}")))
}

fn native_http_client_default() -> Result<reqwest::Client> {
    native_http_client(NATIVE_HTTP_TIMEOUT)
}

/// Short provider-error summary from an error body: `error` /
/// `error_description` / `message` fields only, capped — never a raw dump.
fn provider_error_summary(val: &serde_json::Value) -> String {
    for key in ["error", "description", "message"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str()) {
            return s.chars().take(200).collect();
        }
    }
    String::new()
}

/// Fail on non-2xx statuses and on provider-level error shapes
/// (`{"ok": false, ...}` Slack/Telegram, GraphQL `errors: [...]` Linear)
/// instead of returning the error body as a success (EXT-18).
fn check_provider_response(tool: &str, status: u16, val: &serde_json::Value) -> Result<()> {
    if !(200..300).contains(&status) {
        let summary = provider_error_summary(val);
        return Err(PrimeCortexError::Tool(if summary.is_empty() {
            format!("{tool} HTTP {status}")
        } else {
            format!("{tool} HTTP {status}: {summary}")
        }));
    }
    if val.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        let summary = provider_error_summary(val);
        return Err(PrimeCortexError::Tool(format!(
            "{tool} reported failure: {}",
            if summary.is_empty() {
                "ok=false".to_owned()
            } else {
                summary
            }
        )));
    }
    if let Some(errors) = val.get("errors").and_then(|v| v.as_array())
        && !errors.is_empty()
    {
        let first = errors
            .first()
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("graphql error");
        return Err(PrimeCortexError::Tool(format!(
            "{tool} reported failure: {first}"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Communication & Productivity Plugins (Email, Slack, Discord, Telegram, Notion, Linear)
// ---------------------------------------------------------------------------

struct EmailSendTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for EmailSendTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "email.send".into(),
            description: "Send an email via the native Resend REST API plugin (requires approval)."
                .into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{"to":{"type":"string"},"subject":{"type":"string"},"text":{"type":"string"}},
                "required":["to","subject","text"],
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let cfg = NativePluginsConfig::load(&self.data_dir);
        let key = cfg.get_setting("email", "resend_api_key").ok_or_else(|| {
            PrimeCortexError::Unsupported("Configure Resend API key under Plugins -> Email.".into())
        })?;
        let from = cfg
            .get_setting("email", "from_address")
            .unwrap_or_else(|| "onboarding@resend.dev".into());
        let to = required_string(&arguments, "to")?;
        let subject = required_string(&arguments, "subject")?;
        let text = required_string(&arguments, "text")?;
        let resp = native_http_client_default()?
            .post("https://api.resend.com/emails")
            .header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({"from": from, "to": [to], "subject": subject, "text": text}))
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("email.send: {e}")))?;
        let status = resp.status();
        let val: serde_json::Value = resp.json().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PrimeCortexError::Tool(format!(
                "email.send HTTP {}: {val}",
                status.as_u16()
            )));
        }
        Ok(ToolOutput::ok(val))
    }
}

struct SlackPostTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for SlackPostTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "slack.post".into(),
            description: "Post a message to a Slack channel using the native Slack plugin.".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{"text":{"type":"string"},"channel":{"type":"string"}},
                "required":["text"],
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let text = required_string(&arguments, "text")?;
        let cfg = NativePluginsConfig::load(&self.data_dir);
        if let Some(webhook) = cfg.get_setting("slack", "webhook_url") {
            let resp = native_http_client_default()?
                .post(webhook)
                .json(&serde_json::json!({"text": text}))
                .send()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("slack webhook: {e}")))?;
            let status = resp.status().as_u16();
            if !(200..300).contains(&status) {
                return Err(PrimeCortexError::Tool(format!(
                    "slack webhook HTTP {status}"
                )));
            }
            return Ok(ToolOutput::ok(serde_json::json!({"ok": true})));
        }
        let token = cfg.get_setting("slack", "bot_token").ok_or_else(|| {
            PrimeCortexError::Unsupported(
                "Configure Slack Bot Token or Webhook under Plugins -> Slack.".into(),
            )
        })?;
        let channel = optional_string(&arguments, "channel")?
            .or_else(|| cfg.get_setting("slack", "default_channel"))
            .ok_or_else(|| PrimeCortexError::InvalidInput("missing Slack channel".into()))?;
        let resp = native_http_client_default()?
            .post("https://slack.com/api/chat.postMessage")
            .header("Authorization", format!("Bearer {token}"))
            .json(&serde_json::json!({"channel": channel, "text": text}))
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("slack api: {e}")))?;
        let status = resp.status().as_u16();
        let val: serde_json::Value = resp.json().await.unwrap_or_default();
        check_provider_response("slack.post", status, &val)?;
        Ok(ToolOutput::ok(val))
    }
}

struct DiscordSendTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for DiscordSendTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "discord.send".into(),
            description: "Send a message to Discord via the configured native webhook.".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{"content":{"type":"string"}},
                "required":["content"],
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let content = required_string(&arguments, "content")?;
        let cfg = NativePluginsConfig::load(&self.data_dir);
        let webhook = cfg.get_setting("discord", "webhook_url").ok_or_else(|| {
            PrimeCortexError::Unsupported(
                "Configure a Discord Webhook URL under Plugins -> Discord.".into(),
            )
        })?;
        let resp = native_http_client_default()?
            .post(webhook)
            .json(&serde_json::json!({"content": content}))
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("discord webhook: {e}")))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(PrimeCortexError::Tool(format!(
                "discord webhook HTTP {status}"
            )));
        }
        Ok(ToolOutput::ok(serde_json::json!({"ok": true})))
    }
}

struct TelegramSendTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for TelegramSendTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "telegram.send".into(),
            description: "Send a Telegram message via the configured native Bot API plugin.".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{"text":{"type":"string"},"chat_id":{"type":"string"}},
                "required":["text"],
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let text = required_string(&arguments, "text")?;
        let cfg = NativePluginsConfig::load(&self.data_dir);
        let token = cfg.get_setting("telegram", "bot_token").ok_or_else(|| {
            PrimeCortexError::Unsupported(
                "Configure Telegram Bot Token under Plugins -> Telegram Bot.".into(),
            )
        })?;
        let chat_id = optional_string(&arguments, "chat_id")?
            .or_else(|| cfg.get_setting("telegram", "chat_id"))
            .ok_or_else(|| PrimeCortexError::InvalidInput("missing Telegram chat_id".into()))?;
        let resp = native_http_client_default()?
            .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
            .json(&serde_json::json!({"chat_id": chat_id, "text": text}))
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("telegram api: {e}")))?;
        let status = resp.status().as_u16();
        let val: serde_json::Value = resp.json().await.unwrap_or_default();
        check_provider_response("telegram.send", status, &val)?;
        Ok(ToolOutput::ok(val))
    }
}

struct NotionTool {
    data_dir: Arc<PathBuf>,
    create: bool,
}

#[async_trait]
impl Tool for NotionTool {
    fn definition(&self) -> ToolDefinition {
        if self.create {
            ToolDefinition {
                name: "notion.create_page".into(),
                description: "Create a Notion page via the native Notion REST API.".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"title":{"type":"string"},"content":{"type":"string"},"parent_page_id":{"type":"string"}},
                    "required":["title"],
                    "additionalProperties":false
                }),
                requires_approval: true,
                mutates: true,
            }
        } else {
            ToolDefinition {
                name: "notion.search".into(),
                description: "Search Notion pages and databases via the native Notion REST API."
                    .into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"query":{"type":"string"}},
                    "required":["query"],
                    "additionalProperties":false
                }),
                requires_approval: false,
                mutates: false,
            }
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let cfg = NativePluginsConfig::load(&self.data_dir);
        let key = cfg.get_setting("notion", "api_key").ok_or_else(|| {
            PrimeCortexError::Unsupported(
                "Configure Notion Integration Secret under Plugins -> Notion.".into(),
            )
        })?;
        let client = native_http_client_default()?;
        if self.create {
            let title = required_string(&arguments, "title")?;
            let content = optional_string(&arguments, "content")?.unwrap_or_default();
            let parent = optional_string(&arguments, "parent_page_id")?
                .or_else(|| cfg.get_setting("notion", "parent_page_id"))
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput("missing Notion parent_page_id".into())
                })?;
            let resp = client
                .post("https://api.notion.com/v1/pages")
                .header("Authorization", format!("Bearer {key}"))
                .header("Notion-Version", "2022-06-28")
                .json(&serde_json::json!({
                    "parent": {"page_id": parent},
                    "properties": {"title": {"title": [{"text": {"content": title}}]}},
                    "children": [{"object":"block","type":"paragraph","paragraph":{"rich_text":[{"type":"text","text":{"content": content}}]}}]
                }))
                .send()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("notion create: {e}")))?;
            let status = resp.status().as_u16();
            let val: serde_json::Value = resp.json().await.unwrap_or_default();
            check_provider_response("notion.create_page", status, &val)?;
            Ok(ToolOutput::ok(val))
        } else {
            let query = required_string(&arguments, "query")?;
            let resp = client
                .post("https://api.notion.com/v1/search")
                .header("Authorization", format!("Bearer {key}"))
                .header("Notion-Version", "2022-06-28")
                .json(&serde_json::json!({"query": query, "page_size": 15}))
                .send()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("notion search: {e}")))?;
            let status = resp.status().as_u16();
            let val: serde_json::Value = resp.json().await.unwrap_or_default();
            check_provider_response("notion.search", status, &val)?;
            Ok(ToolOutput::ok(val))
        }
    }
}

struct LinearTool {
    data_dir: Arc<PathBuf>,
    create: bool,
}

#[async_trait]
impl Tool for LinearTool {
    fn definition(&self) -> ToolDefinition {
        if self.create {
            ToolDefinition {
                name: "linear.create_issue".into(),
                description: "Create a Linear issue via native GraphQL API.".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"title":{"type":"string"},"description":{"type":"string"},"team_id":{"type":"string"}},
                    "required":["title"],
                    "additionalProperties":false
                }),
                requires_approval: true,
                mutates: true,
            }
        } else {
            ToolDefinition {
                name: "linear.issues".into(),
                description: "List recent Linear issues via native GraphQL API.".into(),
                parameters: serde_json::json!({"type":"object","properties":{"limit":{"type":"integer"}},"additionalProperties":false}),
                requires_approval: false,
                mutates: false,
            }
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let cfg = NativePluginsConfig::load(&self.data_dir);
        let key = cfg.get_setting("linear", "api_key").ok_or_else(|| {
            PrimeCortexError::Unsupported(
                "Configure Linear API key under Plugins -> Linear.".into(),
            )
        })?;
        let body = if self.create {
            let title = required_string(&arguments, "title")?;
            let desc = optional_string(&arguments, "description")?.unwrap_or_default();
            let team_id = optional_string(&arguments, "team_id")?
                .or_else(|| cfg.get_setting("linear", "team_id"))
                .ok_or_else(|| PrimeCortexError::InvalidInput("missing Linear team_id".into()))?;
            serde_json::json!({
                "query": "mutation($input: IssueCreateInput!) { issueCreate(input: $input) { success issue { id identifier title url } } }",
                "variables": { "input": { "title": title, "description": desc, "teamId": team_id } }
            })
        } else {
            let lim = optional_usize(&arguments, "limit")?
                .unwrap_or(15)
                .clamp(1, 50);
            serde_json::json!({
                "query": format!("{{ issues(first: {lim}) {{ nodes {{ id identifier title url state {{ name }} }} }} }}")
            })
        };
        let resp = native_http_client_default()?
            .post("https://api.linear.app/graphql")
            .header("Authorization", key)
            .json(&body)
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("linear graphql: {e}")))?;
        let status = resp.status().as_u16();
        let val: serde_json::Value = resp.json().await.unwrap_or_default();
        let tool_name = if self.create {
            "linear.create_issue"
        } else {
            "linear.issues"
        };
        check_provider_response(tool_name, status, &val)?;
        Ok(ToolOutput::ok(val))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_and_config_persist_and_mask_secrets() {
        let dir =
            std::env::temp_dir().join(format!("pc-native-plugins-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = NativePluginsConfig::load(&dir);
        assert!(cfg.is_enabled("github"));
        assert!(cfg.is_enabled("canvas"));
        let gh = cfg.plugins.get_mut("github").expect("github entry");
        gh.settings.insert("token".into(), "ghp_secret_123".into());
        gh.account = Some("octocat".into());
        cfg.save(&dir).expect("save");

        let loaded = NativePluginsConfig::load(&dir);
        let views = loaded.views();
        let gh_view = views.iter().find(|v| v.id == "github").expect("gh view");
        assert!(gh_view.connected);
        assert_eq!(gh_view.status_label, "GitHub @octocat");
        assert!(!gh_view.public_settings.contains_key("token"));
        assert!(gh_view.configured_keys.contains(&"token".to_owned()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ics_parser_extracts_events() {
        let sample = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:Launch Demo\nDTSTART:20261214T100000Z\nLOCATION:Berlin\nEND:VEVENT\nEND:VCALENDAR";
        let evs = parse_ics_events(sample, 10);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0]["summary"], "Launch Demo");
        assert_eq!(evs[0]["location"], "Berlin");
    }

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-{}-{}-{}",
            tag,
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn set_plugin_setting(dir: &Path, plugin: &str, key: &str, value: &str) {
        let mut cfg = NativePluginsConfig::load(dir);
        cfg.plugins
            .entry(plugin.to_owned())
            .or_default()
            .settings
            .insert(key.to_owned(), value.to_owned());
        cfg.save(dir).expect("save cfg");
    }

    /// One-shot loopback HTTP fixture: accepts one request, replies with
    /// `status_line` + `body`, returns its base URL.
    async fn one_shot_http(status_line: &str, body: &str) -> String {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture");
        let addr = listener.local_addr().expect("addr");
        let status = status_line.to_owned();
        let body = body.to_owned();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    fn tool_ctx(cwd: &Path) -> ToolContext {
        ToolContext {
            cwd: cwd.to_string_lossy().into_owned(),
            session_id: "ext-test".into(),
        }
    }

    #[tokio::test]
    async fn ext11_github_repo_and_state_are_validated_before_any_request() {
        // No token configured: validation must still fire first (no network).
        let dir = temp_data_dir("ext11");
        let tool = GithubApiTool {
            data_dir: Arc::new(dir.clone()),
            op: GithubOp::Issues,
        };
        let ctx = tool_ctx(&dir);
        let err = tool
            .run(
                &ctx,
                serde_json::json!({ "repo": "../../user/repos", "state": "open" }),
            )
            .await
            .expect_err("traversal repo must be rejected");
        assert!(
            err.to_string().contains("owner/repo"),
            "validation error expected, got: {err}"
        );
        let err = tool
            .run(
                &ctx,
                serde_json::json!({ "repo": "octo/hello", "state": "all&per_page=100" }),
            )
            .await
            .expect_err("injected state must be rejected");
        assert!(
            err.to_string().contains("state"),
            "state validation error expected, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ext18_slack_and_discord_webhook_http_errors_are_tool_errors() {
        let dir = temp_data_dir("ext18");
        let base = one_shot_http("404 Not Found", r#"{"error":"no webhook"}"#).await;
        set_plugin_setting(&dir, "slack", "webhook_url", &format!("{base}/hook"));
        let slack = SlackPostTool {
            data_dir: Arc::new(dir.clone()),
        };
        let err = slack
            .run(&tool_ctx(&dir), serde_json::json!({ "text": "hi" }))
            .await
            .expect_err("slack 404 must be an error, not ok:false");
        assert!(err.to_string().contains("404"), "got: {err}");

        let base = one_shot_http("404 Not Found", r#"{"message":"Unknown Webhook"}"#).await;
        set_plugin_setting(&dir, "discord", "webhook_url", &format!("{base}/hook"));
        let discord = DiscordSendTool {
            data_dir: Arc::new(dir.clone()),
        };
        let err = discord
            .run(&tool_ctx(&dir), serde_json::json!({ "content": "hi" }))
            .await
            .expect_err("discord 404 must be an error, not ok:false");
        assert!(err.to_string().contains("404"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ext19_searxng_provider_uses_configured_endpoint() {
        let dir = temp_data_dir("ext19");
        let base = one_shot_http(
            "200 OK",
            r#"{"results":[{"title":"Fixture Hit","url":"https://example.com/a","content":"snippet"}]}"#,
        )
        .await;
        set_plugin_setting(&dir, "web-search", "provider", "searxng");
        set_plugin_setting(&dir, "web-search", "endpoint", &base);
        let tool = PluginWebSearchTool {
            data_dir: Arc::new(dir.clone()),
        };
        let out = tool
            .run(&tool_ctx(&dir), serde_json::json!({ "query": "rust" }))
            .await
            .expect("searxng fixture search");
        assert_eq!(out.content["provider"], "searxng");
        assert_eq!(out.content["results"][0]["title"], "Fixture Hit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=PC Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git spawn");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn init_repo(tag: &str) -> PathBuf {
        let repo = temp_data_dir(tag);
        git(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("tracked.txt"), "v1\n").expect("write tracked");
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-m", "initial"]);
        repo
    }

    #[tokio::test]
    async fn ext31_git_commit_never_stages_untracked_secret_files() {
        let repo = init_repo("ext31a");
        std::fs::write(repo.join("tracked.txt"), "v2\n").expect("modify tracked");
        std::fs::write(repo.join(".env.local"), "API_KEY=sk-synthetic-secret\n")
            .expect("write env");
        let out = GitCommitTool
            .run(&tool_ctx(&repo), serde_json::json!({ "message": "work" }))
            .await
            .expect("commit tracked change");
        assert_eq!(out.content["committed"], true);
        let tree = git(&repo, &["ls-tree", "-r", "--name-only", "HEAD"]);
        assert!(tree.contains("tracked.txt"), "tree: {tree}");
        assert!(
            !tree.contains(".env.local"),
            "untracked secret file must not enter history: {tree}"
        );
        assert_eq!(git(&repo, &["show", "HEAD:tracked.txt"]), "v2\n");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn ext31_git_commit_refuses_secret_in_tracked_diff() {
        let repo = init_repo("ext31b");
        std::fs::write(
            repo.join("tracked.txt"),
            "v2\napi_key = \"sk-synthetic-secret-2\"\n",
        )
        .expect("modify tracked");
        let res = GitCommitTool
            .run(&tool_ctx(&repo), serde_json::json!({ "message": "work" }))
            .await;
        assert!(res.is_err(), "secret-bearing diff must be refused: {res:?}");
        assert_eq!(git(&repo, &["show", "HEAD:tracked.txt"]), "v1\n");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn ext18_provider_response_helper_rejects_error_shapes() {
        // Non-2xx with a provider error body.
        let err = check_provider_response(
            "telegram.send",
            401,
            &serde_json::json!({"ok": false, "description": "Unauthorized"}),
        )
        .expect_err("401 must fail");
        assert!(err.to_string().contains("401"), "got: {err}");
        // HTTP 200 but provider ok=false (Slack shape).
        assert!(
            check_provider_response(
                "slack.post",
                200,
                &serde_json::json!({"ok": false, "error": "channel_not_found"}),
            )
            .is_err()
        );
        // GraphQL errors array (Linear shape).
        assert!(
            check_provider_response(
                "linear.issues",
                200,
                &serde_json::json!({"errors": [{"message": "bad query"}]}),
            )
            .is_err()
        );
        // Clean success passes.
        assert!(
            check_provider_response("notion.search", 200, &serde_json::json!({"results": []}))
                .is_ok()
        );
    }

    #[tokio::test]
    async fn ext17_timed_client_bounds_a_stalled_endpoint() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_millis(800)).await;
                let body = "{}";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let client = native_http_client(Duration::from_millis(100)).expect("client");
        let started = std::time::Instant::now();
        let res = client.get(format!("http://{addr}/slow")).send().await;
        assert!(res.is_err(), "stalled endpoint must time out, not hang");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout must bound the wait: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn ext19_misconfigured_providers_are_unsupported_not_silent_fallback() {
        let dir = temp_data_dir("ext19b");
        let tool = PluginWebSearchTool {
            data_dir: Arc::new(dir.clone()),
        };
        let ctx = tool_ctx(&dir);
        set_plugin_setting(&dir, "web-search", "provider", "searxng");
        let err = tool
            .run(&ctx, serde_json::json!({ "query": "rust" }))
            .await
            .expect_err("searxng without endpoint must be Unsupported");
        assert!(err.to_string().contains("SearXNG"), "got: {err}");
        set_plugin_setting(&dir, "web-search", "provider", "brave");
        let err = tool
            .run(&ctx, serde_json::json!({ "query": "rust" }))
            .await
            .expect_err("brave without api key must be Unsupported");
        assert!(err.to_string().contains("brave"), "got: {err}");
        set_plugin_setting(&dir, "web-search", "provider", "no-such-backend");
        let err = tool
            .run(&ctx, serde_json::json!({ "query": "rust" }))
            .await
            .expect_err("unknown provider must be Unsupported");
        assert!(err.to_string().contains("no-such-backend"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ext13_github_token_loading_refreshes_expired_oauth_token() {
        let dir = temp_data_dir("ext13gh");
        let base = one_shot_http(
            "200 OK",
            r#"{"access_token":"gh-fresh-token","expires_in":3600}"#,
        )
        .await;
        // OAuth app creds for the github family pointing at the mock.
        let mut apps = super::super::plugin_oauth::OAuthAppsConfig::default();
        apps.apps.insert(
            "github".into(),
            super::super::plugin_oauth::OAuthAppCreds {
                client_id: "cid".into(),
                client_secret: String::new(),
                scopes: None,
                custom_authorize_url: None,
                custom_token_url: Some(format!("{base}/token")),
            },
        );
        apps.save(&dir).expect("save apps");
        let mut cfg = NativePluginsConfig::load(&dir);
        let gh = cfg.plugins.entry("github".into()).or_default();
        gh.settings.insert("token".into(), "gh-stale-token".into());
        gh.settings.insert("auth_method".into(), "oauth2".into());
        gh.settings
            .insert("oauth_refresh_token".into(), "gh-rt-1".into());
        gh.settings.insert("oauth_expires_at".into(), "0".into());
        cfg.save(&dir).expect("save cfg");

        let tool = GithubApiTool {
            data_dir: Arc::new(dir.clone()),
            op: GithubOp::Whoami,
        };
        let resolved = tool.resolved_token().await.expect("refresh");
        assert_eq!(resolved, "gh-fresh-token");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
