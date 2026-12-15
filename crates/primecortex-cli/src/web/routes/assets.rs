//! Static UI assets (T6): the split web frontend under `ui/`
//! (`app.css` + `css/*.css`, `js/*.js` ES modules, plus the
//! `html/*.html` shell partials assembled in `web/mod.rs`),
//! embedded at compile time with `include_str!` -- no build step,
//! no filesystem reads at runtime. Served ungated like the HTML
//! shell itself (the API behind the UI stays token-gated); the
//! bodies contain no secrets, only markup/styles/code.
//!
//! `UI_ASSETS` is the single allowlist table (path, content type,
//! body); the orphan test in `web/tests/ui_assets.rs` walks the
//! `ui/` tree and fails if a served-type file is missing from the
//! table or a table entry has no file. Every asset response
//! carries `Cache-Control: no-cache` so a browser never mixes
//! module versions after a binary upgrade.

use super::*;

const ASSET_APP_CSS: &str = include_str!("../ui/app.css");
const ASSET_CSS_COMPONENTS_CSS: &str = include_str!("../ui/css/components.css");
const ASSET_CSS_OVERRIDES_CSS: &str = include_str!("../ui/css/overrides.css");
const ASSET_CSS_VIEWS_CSS: &str = include_str!("../ui/css/views.css");
const ASSET_JS_API_JS: &str = include_str!("../ui/js/api.js");
const ASSET_JS_APPROVAL_MODE_JS: &str = include_str!("../ui/js/approval-mode.js");
const ASSET_JS_APPROVALS_JS: &str = include_str!("../ui/js/approvals.js");
const ASSET_JS_ATTACHMENTS_JS: &str = include_str!("../ui/js/attachments.js");
const ASSET_JS_AUDIT_JS: &str = include_str!("../ui/js/audit.js");
const ASSET_JS_AUTH_OVERLAY_JS: &str = include_str!("../ui/js/auth-overlay.js");
const ASSET_JS_BROWSER_VIEW_JS: &str = include_str!("../ui/js/browser-view.js");
const ASSET_JS_CANVAS_JS: &str = include_str!("../ui/js/canvas.js");
const ASSET_JS_COMPOSER_JS: &str = include_str!("../ui/js/composer.js");
const ASSET_JS_CORE_HEAD_JS: &str = include_str!("../ui/js/core-head.js");
const ASSET_JS_CORE_VIEWS_JS: &str = include_str!("../ui/js/core-views.js");
const ASSET_JS_DICTATION_JS: &str = include_str!("../ui/js/dictation.js");
const ASSET_JS_EFFORT_JS: &str = include_str!("../ui/js/effort.js");
const ASSET_JS_I18N_JS: &str = include_str!("../ui/js/i18n.js");
const ASSET_JS_INBOX_JS: &str = include_str!("../ui/js/inbox.js");
const ASSET_JS_INSPECTOR_JS: &str = include_str!("../ui/js/inspector.js");
const ASSET_JS_LIVE_CALL_JS: &str = include_str!("../ui/js/live-call.js");
const ASSET_JS_MAIN_JS: &str = include_str!("../ui/js/main.js");
const ASSET_JS_MARKDOWN_JS: &str = include_str!("../ui/js/markdown.js");
const ASSET_JS_MCP_JS: &str = include_str!("../ui/js/mcp.js");
const ASSET_JS_MEDIA_SUITE_JS: &str = include_str!("../ui/js/media-suite.js");
const ASSET_JS_MEMORY_GRAPH_JS: &str = include_str!("../ui/js/memory-graph.js");
const ASSET_JS_MEMORY_JS: &str = include_str!("../ui/js/memory.js");
const ASSET_JS_MENTIONS_JS: &str = include_str!("../ui/js/mentions.js");
const ASSET_JS_MODALS_JS: &str = include_str!("../ui/js/modals.js");
const ASSET_JS_MODELPICKER_JS: &str = include_str!("../ui/js/modelpicker.js");
const ASSET_JS_PLUGINS_A_JS: &str = include_str!("../ui/js/plugins-a.js");
const ASSET_JS_PLUGINS_B_JS: &str = include_str!("../ui/js/plugins-b.js");
const ASSET_JS_PLUGINS_OAUTH_DONE_JS: &str = include_str!("../ui/js/plugins-oauth-done.js");
const ASSET_JS_PLUGINS_VIEW_JS: &str = include_str!("../ui/js/plugins-view.js");
const ASSET_JS_PCM_WORKLET_JS: &str = include_str!("../ui/js/pcm-worklet.js");
const ASSET_JS_PROACTIVE_CARDS_JS: &str = include_str!("../ui/js/proactive-cards.js");
const ASSET_JS_PROVIDERS_A_JS: &str = include_str!("../ui/js/providers-a.js");
const ASSET_JS_PROVIDERS_B_JS: &str = include_str!("../ui/js/providers-b.js");
const ASSET_JS_REMOTE_JS: &str = include_str!("../ui/js/remote.js");
const ASSET_JS_ROUTINES_JS: &str = include_str!("../ui/js/routines.js");
const ASSET_JS_RULES_JS: &str = include_str!("../ui/js/rules.js");
const ASSET_JS_SANITIZE_JS: &str = include_str!("../ui/js/sanitize.js");
const ASSET_JS_SCHEDULES_JS: &str = include_str!("../ui/js/schedules.js");
const ASSET_JS_SESSIONS_JS: &str = include_str!("../ui/js/sessions.js");
const ASSET_JS_SETTINGS_UI_JS: &str = include_str!("../ui/js/settings-ui.js");
const ASSET_JS_SKILLS_JS: &str = include_str!("../ui/js/skills.js");
const ASSET_JS_SPLIT_BROWSER_A_JS: &str = include_str!("../ui/js/split-browser-a.js");
const ASSET_JS_SPLIT_BROWSER_B_JS: &str = include_str!("../ui/js/split-browser-b.js");
const ASSET_JS_SPLIT_DRAG_JS: &str = include_str!("../ui/js/split-drag.js");
const ASSET_JS_SPLIT_MIRROR_JS: &str = include_str!("../ui/js/split-mirror.js");
const ASSET_JS_SPLIT_PANE_JS: &str = include_str!("../ui/js/split-pane.js");
const ASSET_JS_SPLIT_TABS_JS: &str = include_str!("../ui/js/split-tabs.js");
const ASSET_JS_STATE_JS: &str = include_str!("../ui/js/state.js");
const ASSET_JS_SUBAGENTS_JS: &str = include_str!("../ui/js/subagents.js");
const ASSET_JS_TEAM_KNOWLEDGE_JS: &str = include_str!("../ui/js/team-knowledge.js");
const ASSET_JS_TEAMS_JS: &str = include_str!("../ui/js/teams.js");
const ASSET_JS_TERMINAL_CORE_JS: &str = include_str!("../ui/js/terminal-core.js");
const ASSET_JS_TERMINAL_WS_JS: &str = include_str!("../ui/js/terminal-ws.js");
const ASSET_JS_THEMES_JS: &str = include_str!("../ui/js/themes.js");
const ASSET_JS_VAULT_JS: &str = include_str!("../ui/js/vault.js");
const ASSET_JS_WORKGROUP_JS: &str = include_str!("../ui/js/workgroup.js");
const ASSET_JS_WORKSPACE_JS: &str = include_str!("../ui/js/workspace.js");

/// One embedded UI asset: its path below `/ui/` (e.g.
/// `js/main.js`), the `Content-Type` it is served with, and
/// its compile-time-embedded body.
#[derive(Debug)]
pub(crate) struct UiAsset {
    /// Path below `/ui/`.
    pub(crate) path: &'static str,
    /// `Content-Type` header value for this asset.
    pub(crate) content_type: &'static str,
    /// Embedded body.
    pub(crate) body: &'static str,
}

/// Every served UI asset, keyed by path below `/ui/`.
pub(crate) const UI_ASSETS: &[UiAsset] = &[
    UiAsset { path: "app.css", content_type: "text/css; charset=utf-8", body: ASSET_APP_CSS },
    UiAsset { path: "css/components.css", content_type: "text/css; charset=utf-8", body: ASSET_CSS_COMPONENTS_CSS },
    UiAsset { path: "css/overrides.css", content_type: "text/css; charset=utf-8", body: ASSET_CSS_OVERRIDES_CSS },
    UiAsset { path: "css/views.css", content_type: "text/css; charset=utf-8", body: ASSET_CSS_VIEWS_CSS },
    UiAsset { path: "js/api.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_API_JS },
    UiAsset { path: "js/approval-mode.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_APPROVAL_MODE_JS },
    UiAsset { path: "js/approvals.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_APPROVALS_JS },
    UiAsset { path: "js/attachments.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_ATTACHMENTS_JS },
    UiAsset { path: "js/audit.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_AUDIT_JS },
    UiAsset { path: "js/auth-overlay.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_AUTH_OVERLAY_JS },
    UiAsset { path: "js/browser-view.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_BROWSER_VIEW_JS },
    UiAsset { path: "js/canvas.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_CANVAS_JS },
    UiAsset { path: "js/composer.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_COMPOSER_JS },
    UiAsset { path: "js/core-head.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_CORE_HEAD_JS },
    UiAsset { path: "js/core-views.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_CORE_VIEWS_JS },
    UiAsset { path: "js/dictation.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_DICTATION_JS },
    UiAsset { path: "js/effort.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_EFFORT_JS },
    UiAsset { path: "js/i18n.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_I18N_JS },
    UiAsset { path: "js/inbox.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_INBOX_JS },
    UiAsset { path: "js/inspector.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_INSPECTOR_JS },
    UiAsset { path: "js/live-call.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_LIVE_CALL_JS },
    UiAsset { path: "js/main.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_MAIN_JS },
    UiAsset { path: "js/markdown.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_MARKDOWN_JS },
    UiAsset { path: "js/mcp.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_MCP_JS },
    UiAsset { path: "js/media-suite.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_MEDIA_SUITE_JS },
    UiAsset { path: "js/memory-graph.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_MEMORY_GRAPH_JS },
    UiAsset { path: "js/memory.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_MEMORY_JS },
    UiAsset { path: "js/mentions.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_MENTIONS_JS },
    UiAsset { path: "js/modals.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_MODALS_JS },
    UiAsset { path: "js/modelpicker.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_MODELPICKER_JS },
    UiAsset { path: "js/plugins-a.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_PLUGINS_A_JS },
    UiAsset { path: "js/plugins-b.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_PLUGINS_B_JS },
    UiAsset { path: "js/plugins-oauth-done.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_PLUGINS_OAUTH_DONE_JS },
    UiAsset { path: "js/plugins-view.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_PLUGINS_VIEW_JS },
    UiAsset { path: "js/pcm-worklet.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_PCM_WORKLET_JS },
    UiAsset { path: "js/proactive-cards.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_PROACTIVE_CARDS_JS },
    UiAsset { path: "js/providers-a.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_PROVIDERS_A_JS },
    UiAsset { path: "js/providers-b.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_PROVIDERS_B_JS },
    UiAsset { path: "js/remote.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_REMOTE_JS },
    UiAsset { path: "js/routines.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_ROUTINES_JS },
    UiAsset { path: "js/rules.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_RULES_JS },
    UiAsset { path: "js/sanitize.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SANITIZE_JS },
    UiAsset { path: "js/schedules.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SCHEDULES_JS },
    UiAsset { path: "js/sessions.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SESSIONS_JS },
    UiAsset { path: "js/settings-ui.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SETTINGS_UI_JS },
    UiAsset { path: "js/skills.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SKILLS_JS },
    UiAsset { path: "js/split-browser-a.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SPLIT_BROWSER_A_JS },
    UiAsset { path: "js/split-browser-b.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SPLIT_BROWSER_B_JS },
    UiAsset { path: "js/split-drag.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SPLIT_DRAG_JS },
    UiAsset { path: "js/split-mirror.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SPLIT_MIRROR_JS },
    UiAsset { path: "js/split-pane.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SPLIT_PANE_JS },
    UiAsset { path: "js/split-tabs.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SPLIT_TABS_JS },
    UiAsset { path: "js/state.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_STATE_JS },
    UiAsset { path: "js/subagents.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_SUBAGENTS_JS },
    UiAsset { path: "js/team-knowledge.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_TEAM_KNOWLEDGE_JS },
    UiAsset { path: "js/teams.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_TEAMS_JS },
    UiAsset { path: "js/terminal-core.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_TERMINAL_CORE_JS },
    UiAsset { path: "js/terminal-ws.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_TERMINAL_WS_JS },
    UiAsset { path: "js/themes.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_THEMES_JS },
    UiAsset { path: "js/vault.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_VAULT_JS },
    UiAsset { path: "js/workgroup.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_WORKGROUP_JS },
    UiAsset { path: "js/workspace.js", content_type: "text/javascript; charset=utf-8", body: ASSET_JS_WORKSPACE_JS },
];

/// Serve one embedded UI asset by its path below `/ui/`
/// (e.g. `js/main.js`, `app.css`, `css/views.css`) with
/// `Cache-Control: no-cache`. Unknown paths and any `..`
/// segment are a 404: the table is allowlist-only, so
/// traversal strings simply never match.
pub(crate) async fn ui_asset(AxPath(asset): AxPath<String>) -> Response {
    match UI_ASSETS.iter().find(|entry| entry.path == asset.as_str()) {
        Some(entry) => (
            [
                (header::CONTENT_TYPE, entry.content_type),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            entry.body,
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            r#"{"error":"unknown ui asset"}"#,
        )
            .into_response(),
    }
}
