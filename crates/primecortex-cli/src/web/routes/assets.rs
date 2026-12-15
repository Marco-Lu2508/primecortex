//! Static UI assets (T6): the split web frontend under `ui/`
//! (`index.html`, `app.css` + `css/*.css`, `js/*.js` ES modules),
//! embedded at compile time with `include_str!` -- no build step,
//! no filesystem reads at runtime. Served ungated like the HTML
//! shell itself (the API behind the UI stays token-gated); the
//! bodies contain no secrets, only markup/styles/code.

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

/// Serve one embedded UI asset by its path below `/ui/`
/// (e.g. `js/main.js`, `app.css`, `css/views.css`).
/// Unknown paths and any `..` segment are a 404: the match table
/// is allowlist-only, so traversal strings simply never match.
pub(crate) async fn ui_asset(AxPath(asset): AxPath<String>) -> Response {
    let (body, content_type): (&str, &str) = match asset.as_str() {
        "app.css" => (ASSET_APP_CSS, "text/css; charset=utf-8"),
        "css/components.css" => (ASSET_CSS_COMPONENTS_CSS, "text/css; charset=utf-8"),
        "css/overrides.css" => (ASSET_CSS_OVERRIDES_CSS, "text/css; charset=utf-8"),
        "css/views.css" => (ASSET_CSS_VIEWS_CSS, "text/css; charset=utf-8"),
        "js/api.js" => (ASSET_JS_API_JS, "text/javascript; charset=utf-8"),
        "js/approval-mode.js" => (ASSET_JS_APPROVAL_MODE_JS, "text/javascript; charset=utf-8"),
        "js/approvals.js" => (ASSET_JS_APPROVALS_JS, "text/javascript; charset=utf-8"),
        "js/attachments.js" => (ASSET_JS_ATTACHMENTS_JS, "text/javascript; charset=utf-8"),
        "js/audit.js" => (ASSET_JS_AUDIT_JS, "text/javascript; charset=utf-8"),
        "js/auth-overlay.js" => (ASSET_JS_AUTH_OVERLAY_JS, "text/javascript; charset=utf-8"),
        "js/browser-view.js" => (ASSET_JS_BROWSER_VIEW_JS, "text/javascript; charset=utf-8"),
        "js/canvas.js" => (ASSET_JS_CANVAS_JS, "text/javascript; charset=utf-8"),
        "js/composer.js" => (ASSET_JS_COMPOSER_JS, "text/javascript; charset=utf-8"),
        "js/core-head.js" => (ASSET_JS_CORE_HEAD_JS, "text/javascript; charset=utf-8"),
        "js/core-views.js" => (ASSET_JS_CORE_VIEWS_JS, "text/javascript; charset=utf-8"),
        "js/dictation.js" => (ASSET_JS_DICTATION_JS, "text/javascript; charset=utf-8"),
        "js/effort.js" => (ASSET_JS_EFFORT_JS, "text/javascript; charset=utf-8"),
        "js/i18n.js" => (ASSET_JS_I18N_JS, "text/javascript; charset=utf-8"),
        "js/inbox.js" => (ASSET_JS_INBOX_JS, "text/javascript; charset=utf-8"),
        "js/inspector.js" => (ASSET_JS_INSPECTOR_JS, "text/javascript; charset=utf-8"),
        "js/live-call.js" => (ASSET_JS_LIVE_CALL_JS, "text/javascript; charset=utf-8"),
        "js/main.js" => (ASSET_JS_MAIN_JS, "text/javascript; charset=utf-8"),
        "js/markdown.js" => (ASSET_JS_MARKDOWN_JS, "text/javascript; charset=utf-8"),
        "js/mcp.js" => (ASSET_JS_MCP_JS, "text/javascript; charset=utf-8"),
        "js/media-suite.js" => (ASSET_JS_MEDIA_SUITE_JS, "text/javascript; charset=utf-8"),
        "js/memory-graph.js" => (ASSET_JS_MEMORY_GRAPH_JS, "text/javascript; charset=utf-8"),
        "js/memory.js" => (ASSET_JS_MEMORY_JS, "text/javascript; charset=utf-8"),
        "js/mentions.js" => (ASSET_JS_MENTIONS_JS, "text/javascript; charset=utf-8"),
        "js/modals.js" => (ASSET_JS_MODALS_JS, "text/javascript; charset=utf-8"),
        "js/modelpicker.js" => (ASSET_JS_MODELPICKER_JS, "text/javascript; charset=utf-8"),
        "js/plugins-a.js" => (ASSET_JS_PLUGINS_A_JS, "text/javascript; charset=utf-8"),
        "js/plugins-b.js" => (ASSET_JS_PLUGINS_B_JS, "text/javascript; charset=utf-8"),
        "js/plugins-oauth-done.js" => (
            ASSET_JS_PLUGINS_OAUTH_DONE_JS,
            "text/javascript; charset=utf-8",
        ),
        "js/plugins-view.js" => (ASSET_JS_PLUGINS_VIEW_JS, "text/javascript; charset=utf-8"),
        "js/pcm-worklet.js" => (ASSET_JS_PCM_WORKLET_JS, "text/javascript; charset=utf-8"),
        "js/proactive-cards.js" => (
            ASSET_JS_PROACTIVE_CARDS_JS,
            "text/javascript; charset=utf-8",
        ),
        "js/providers-a.js" => (ASSET_JS_PROVIDERS_A_JS, "text/javascript; charset=utf-8"),
        "js/providers-b.js" => (ASSET_JS_PROVIDERS_B_JS, "text/javascript; charset=utf-8"),
        "js/remote.js" => (ASSET_JS_REMOTE_JS, "text/javascript; charset=utf-8"),
        "js/routines.js" => (ASSET_JS_ROUTINES_JS, "text/javascript; charset=utf-8"),
        "js/rules.js" => (ASSET_JS_RULES_JS, "text/javascript; charset=utf-8"),
        "js/sanitize.js" => (ASSET_JS_SANITIZE_JS, "text/javascript; charset=utf-8"),
        "js/schedules.js" => (ASSET_JS_SCHEDULES_JS, "text/javascript; charset=utf-8"),
        "js/sessions.js" => (ASSET_JS_SESSIONS_JS, "text/javascript; charset=utf-8"),
        "js/settings-ui.js" => (ASSET_JS_SETTINGS_UI_JS, "text/javascript; charset=utf-8"),
        "js/skills.js" => (ASSET_JS_SKILLS_JS, "text/javascript; charset=utf-8"),
        "js/split-browser-a.js" => (
            ASSET_JS_SPLIT_BROWSER_A_JS,
            "text/javascript; charset=utf-8",
        ),
        "js/split-browser-b.js" => (
            ASSET_JS_SPLIT_BROWSER_B_JS,
            "text/javascript; charset=utf-8",
        ),
        "js/split-drag.js" => (ASSET_JS_SPLIT_DRAG_JS, "text/javascript; charset=utf-8"),
        "js/split-mirror.js" => (ASSET_JS_SPLIT_MIRROR_JS, "text/javascript; charset=utf-8"),
        "js/split-pane.js" => (ASSET_JS_SPLIT_PANE_JS, "text/javascript; charset=utf-8"),
        "js/split-tabs.js" => (ASSET_JS_SPLIT_TABS_JS, "text/javascript; charset=utf-8"),
        "js/state.js" => (ASSET_JS_STATE_JS, "text/javascript; charset=utf-8"),
        "js/subagents.js" => (ASSET_JS_SUBAGENTS_JS, "text/javascript; charset=utf-8"),
        "js/team-knowledge.js" => (ASSET_JS_TEAM_KNOWLEDGE_JS, "text/javascript; charset=utf-8"),
        "js/teams.js" => (ASSET_JS_TEAMS_JS, "text/javascript; charset=utf-8"),
        "js/terminal-core.js" => (ASSET_JS_TERMINAL_CORE_JS, "text/javascript; charset=utf-8"),
        "js/terminal-ws.js" => (ASSET_JS_TERMINAL_WS_JS, "text/javascript; charset=utf-8"),
        "js/themes.js" => (ASSET_JS_THEMES_JS, "text/javascript; charset=utf-8"),
        "js/vault.js" => (ASSET_JS_VAULT_JS, "text/javascript; charset=utf-8"),
        "js/workgroup.js" => (ASSET_JS_WORKGROUP_JS, "text/javascript; charset=utf-8"),
        "js/workspace.js" => (ASSET_JS_WORKSPACE_JS, "text/javascript; charset=utf-8"),
        _ => {
            return (
                StatusCode::NOT_FOUND,
                [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                r#"{"error":"unknown ui asset"}"#,
            )
                .into_response();
        }
    };
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}
