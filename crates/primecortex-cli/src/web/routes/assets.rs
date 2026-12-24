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

/// Every served UI asset as `(path, content_type, body)` rows, keyed
/// by path below `/ui/` (e.g. `js/main.js`). This table is the single
/// allowlist the handler looks up; bodies are embedded with
/// `include_str!` at compile time.
pub(crate) const UI_ASSETS: &[(&str, &str, &str)] = &[
    (
        "css/browser-parity.css",
        "text/css; charset=utf-8",
        include_str!("../ui/css/browser-parity.css"),
    ),
    (
        "app.css",
        "text/css; charset=utf-8",
        include_str!("../ui/app.css"),
    ),
    (
        "css/components.css",
        "text/css; charset=utf-8",
        include_str!("../ui/css/components.css"),
    ),
    (
        "css/fonts.css",
        "text/css; charset=utf-8",
        include_str!("../ui/css/fonts.css"),
    ),
    (
        "css/overrides.css",
        "text/css; charset=utf-8",
        include_str!("../ui/css/overrides.css"),
    ),
    (
        "css/shell.css",
        "text/css; charset=utf-8",
        include_str!("../ui/css/shell.css"),
    ),
    (
        "css/theme.css",
        "text/css; charset=utf-8",
        include_str!("../ui/css/theme.css"),
    ),
    (
        "css/cgpt.css",
        "text/css; charset=utf-8",
        include_str!("../ui/css/cgpt.css"),
    ),
    (
        "css/views.css",
        "text/css; charset=utf-8",
        include_str!("../ui/css/views.css"),
    ),
    (
        "js/api.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/api.js"),
    ),
    (
        "js/approval-mode.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/approval-mode.js"),
    ),
    (
        "js/notice.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/notice.js"),
    ),
    (
        "js/popover.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/popover.js"),
    ),
    (
        "js/turn-stream.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/turn-stream.js"),
    ),
    (
        "js/turn-end.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/turn-end.js"),
    ),
    (
        "js/approvals.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/approvals.js"),
    ),
    (
        "js/attachments.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/attachments.js"),
    ),
    (
        "js/audit.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/audit.js"),
    ),
    (
        "js/auth-overlay.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/auth-overlay.js"),
    ),
    (
        "js/annotate.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/annotate.js"),
    ),
    (
        "js/browser-parity.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/browser-parity.js"),
    ),
    (
        "js/browser-view.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/browser-view.js"),
    ),
    (
        "js/canvas.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/canvas.js"),
    ),
    (
        "js/navigation.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/navigation.js"),
    ),
    (
        "js/command-menu.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/command-menu.js"),
    ),
    (
        "js/composer.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/composer.js"),
    ),
    (
        "js/core-head.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/core-head.js"),
    ),
    (
        "js/core-views.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/core-views.js"),
    ),
    (
        "js/dictation.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/dictation.js"),
    ),
    (
        "js/effort.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/effort.js"),
    ),
    (
        "js/i18n-strings-settings.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/i18n-strings-settings.js"),
    ),
    (
        "js/i18n-strings-views-a.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/i18n-strings-views-a.js"),
    ),
    (
        "js/i18n-strings-views-b.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/i18n-strings-views-b.js"),
    ),
    (
        "js/i18n-strings-dyn-a.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/i18n-strings-dyn-a.js"),
    ),
    (
        "js/i18n-strings-dyn-b.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/i18n-strings-dyn-b.js"),
    ),
    (
        "js/i18n.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/i18n.js"),
    ),
    (
        "js/inbox.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/inbox.js"),
    ),
    (
        "js/inspector.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/inspector.js"),
    ),
    (
        "js/live-call.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/live-call.js"),
    ),
    (
        "js/main.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/main.js"),
    ),
    (
        "js/markdown.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/markdown.js"),
    ),
    (
        "js/mcp.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/mcp.js"),
    ),
    (
        "js/media-suite.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/media-suite.js"),
    ),
    (
        "js/memory-graph.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/memory-graph.js"),
    ),
    (
        "js/memory.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/memory.js"),
    ),
    (
        "js/mentions.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/mentions.js"),
    ),
    (
        "js/modals.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/modals.js"),
    ),
    (
        "js/modelpicker.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/modelpicker.js"),
    ),
    (
        "js/plugins-a.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/plugins-a.js"),
    ),
    (
        "js/plugins-b.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/plugins-b.js"),
    ),
    (
        "js/plugins-oauth-done.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/plugins-oauth-done.js"),
    ),
    (
        "js/plugins-view.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/plugins-view.js"),
    ),
    (
        "js/pcm-worklet.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/pcm-worklet.js"),
    ),
    (
        "js/proactive-cards.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/proactive-cards.js"),
    ),
    (
        "js/providers-a.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/providers-a.js"),
    ),
    (
        "js/providers-b.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/providers-b.js"),
    ),
    (
        "js/remote.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/remote.js"),
    ),
    (
        "js/routines.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/routines.js"),
    ),
    (
        "js/rules.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/rules.js"),
    ),
    (
        "js/sanitize.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/sanitize.js"),
    ),
    (
        "js/schedules.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/schedules.js"),
    ),
    (
        "js/sessions.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/sessions.js"),
    ),
    (
        "js/settings-ui.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/settings-ui.js"),
    ),
    (
        "js/shell-notify.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/shell-notify.js"),
    ),
    (
        "js/shell-bridge.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/shell-bridge.js"),
    ),
    (
        "js/skills.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/skills.js"),
    ),
    (
        "js/native-browser.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/native-browser.js"),
    ),
    (
        "js/split-browser-a.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/split-browser-a.js"),
    ),
    (
        "js/split-browser-b.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/split-browser-b.js"),
    ),
    (
        "js/split-drag.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/split-drag.js"),
    ),
    (
        "js/split-mirror.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/split-mirror.js"),
    ),
    (
        "js/split-pane.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/split-pane.js"),
    ),
    (
        "js/split-tabs.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/split-tabs.js"),
    ),
    (
        "js/state.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/state.js"),
    ),
    (
        "js/subagents.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/subagents.js"),
    ),
    (
        "js/team-knowledge.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/team-knowledge.js"),
    ),
    (
        "js/teams.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/teams.js"),
    ),
    (
        "js/terminal-core.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/terminal-core.js"),
    ),
    (
        "js/terminal-ws.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/terminal-ws.js"),
    ),
    (
        "js/theme-model.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/theme-model.js"),
    ),
    (
        "js/themes.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/themes.js"),
    ),
    (
        "js/ui-helpers.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/ui-helpers.js"),
    ),
    (
        "js/vault.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/vault.js"),
    ),
    (
        "js/workgroup.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/workgroup.js"),
    ),
    (
        "js/workspace.js",
        "text/javascript; charset=utf-8",
        include_str!("../ui/js/workspace.js"),
    ),
];

/// Self-hosted font files (latin variable woff2; SIL OFL 1.1 —
/// license text in `ui/fonts/OFL.txt` next to them). Binary
/// bodies, so this table is separate from the `&str` text table.
/// Served with a long immutable cache: the URLs are versioned by
/// the binary build that embeds them, and `@font-face` URLs in
/// `css/fonts.css` are the only referrers.
pub(crate) const UI_FONT_ASSETS: &[(&str, &str, &[u8])] = &[
    (
        "fonts/inter-latin.woff2",
        "font/woff2",
        include_bytes!("../ui/fonts/inter-latin.woff2"),
    ),
    (
        "fonts/jetbrains-mono-latin.woff2",
        "font/woff2",
        include_bytes!("../ui/fonts/jetbrains-mono-latin.woff2"),
    ),
    (
        "fonts/newsreader-latin.woff2",
        "font/woff2",
        include_bytes!("../ui/fonts/newsreader-latin.woff2"),
    ),
    (
        "fonts/OFL.txt",
        "text/plain; charset=utf-8",
        include_bytes!("../ui/fonts/OFL.txt"),
    ),
];

/// Serve one embedded UI asset by its path below `/ui/`
/// (e.g. `js/main.js`, `app.css`, `css/views.css`) with
/// `Cache-Control: no-cache`. Unknown paths and any `..`
/// segment are a 404: the table is allowlist-only, so
/// traversal strings simply never match.
pub(crate) async fn ui_asset(AxPath(asset): AxPath<String>) -> Response {
    if let Some(entry) = UI_ASSETS.iter().find(|entry| entry.0 == asset.as_str()) {
        return (
            [
                (header::CONTENT_TYPE, entry.1),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            entry.2,
        )
            .into_response();
    }
    if let Some(entry) = UI_FONT_ASSETS
        .iter()
        .find(|entry| entry.0 == asset.as_str())
    {
        return (
            [
                (header::CONTENT_TYPE, entry.1),
                (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ],
            entry.2,
        )
            .into_response();
    }
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        r#"{"error":"unknown ui asset"}"#,
    )
        .into_response()
}
