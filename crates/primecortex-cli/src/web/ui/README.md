# Web UI assets (T6 split)

The former single-file `web/index.html` (9,228 lines) is split into
embedded, no-build-step ES modules:

- `html/*.html` — markup shell partials by area (head, sidebar,
  topbar/chat, views, drawers, inspector), assembled at compile
  time with `concat!(include_str!(…))` into `INDEX_HTML` in
  `web/mod.rs`. No inline `<script>`, no inline `<style>`, no inline
  event handlers. Loads stylesheets and one
  `<script type="module" src="/ui/js/main.js">`.
- `app.css`, `css/components.css`, `css/views.css`, `css/overrides.css`
  — the former `<style>` block, split at top-level rule boundaries
  (byte-preserved, linked in cascade order).
- `js/*.js` — the former inline script, split by area into ES modules
  (`api` surface unchanged: every former `fetch`/`EventSource`/
  `WebSocket` path is preserved verbatim). `js/main.js` imports all
  feature modules in the original monolith order. `js/state.js` owns
  the shared mutable UI state; cross-module writes go through its
  exported setters (ES-module imports are read-only).
- Served by `web/routes/assets.rs` (`GET /ui/{*asset}`, one const
  allowlist table over `include_str!` bodies, `Cache-Control:
  no-cache` on every asset) and the shell via the existing
  `GET /` route. Asset bodies are public code (no secrets); `/api/*`
  stays token-gated as before. The table is kept complete by the
  orphan test in `web/tests/ui_assets.rs`, which walks this tree.

## Security hardening in this split (finding C11, client side)

- `escapeHtml` (in `js/sanitize.js`, re-exported by `js/markdown.js`)
  now escapes `& < > " ' \``.
- `safeUrl` (same DOM-free module) validates URLs with the WHATWG
  `URL` parser and allows only `http:`/`https:` (relative and
  protocol-relative references resolve to those and stay allowed);
  every other scheme — including tab/C0-control-obfuscated
  `javascript:` — becomes `#`. It is applied at every server/model
  fed `href`/`src` sink: attachment `download_url`s
  (`js/attachments.js`), plugin `console_url` (`js/plugins-a.js`),
  provider OAuth `authorize_url` (`js/providers-b.js`), and the
  media-suite artifact templates (`js/media-suite.js`). Locally
  created `blob:` URLs (live browser frames) and `data:image/jpeg`
  frames are browser-generated from binary frames, not server/model
  strings, and stay as they are.
- The live-call AudioWorklet is a served asset (`js/pcm-worklet.js`,
  loaded with `addModule("/ui/js/pcm-worklet.js")`), so no `blob:`
  script source is needed for it.
- The `window` `message` listener in `js/plugins-oauth-done.js`
  ignores events whose `event.origin` is not
  `window.location.origin`.
- All former inline `onclick=` templates (inspector buttons,
  code-block Copy buttons, provider-retry button, media lightbox
  images) became `data-*` hooks wired with `addEventListener`
  (delegation where content is re-rendered).

## What a strict CSP still needs (measured, T6-fix)

`script-src 'self'` covers the UI's own modules and the
`pcm-worklet.js` AudioWorklet (worklets fall back to `script-src`
where `worker-src` is unset; adding `worker-src 'self'` is harmless).
It is not by itself sufficient for a strict page policy. Measured
remaining needs:

- `style-src 'unsafe-inline'` (or `style-src-attr 'unsafe-inline'`
  plus the same for style elements): 461 `style="…"` occurrences
  (349 in the shell markup, 112 in JS templates) plus 22 `cssText`
  assignments in JS. These are generated from code, not user HTML.
- Google Fonts: `style-src https://fonts.googleapis.com` and
  `font-src https://fonts.gstatic.com` (the shell links both).
- `img-src 'self' data: blob:` — `data:image/jpeg` live frames and
  `blob:` browser frames; `media-src 'self' data: blob:` — TTS
  `data:` audio and media artifacts.
- `connect-src 'self' ws: wss:` — same-origin fetch/EventSource plus
  WebSocket streams (terminal, browser, split browser, live call).
- Canvas artifact iframe: `js/canvas.js` sets `frame.srcdoc` to
  server-stored artifact HTML. A `srcdoc` frame inherits the page
  CSP, so artifact inline scripts would be blocked. Serving
  artifacts needs a separate artifact route with its own CSP —
  integration item, not covered by `script-src 'self'` here.
- The server-rendered OAuth callback page
  (`web/routes/plugins.rs`, outside the T6 UI ownership) contains an
  inline `<script>` that posts back to `window.opener`; a strict
  `script-src 'self'` page policy would block it. It needs a CSP
  exception for that route or a move to a served asset — T8A owns
  that file.

No CSP header is set by the UI assets themselves; the header lives
with the server routing code (T8A).

## Regeneration

The split was produced by exact line-range extraction from the
pristine monolith plus the mechanical rewrites documented in each
module header and this file. Treat `js/*.js` as source: edit here,
not in any remaining monolith copy.

## ChatGPT-parity design layer (feat/cgpt-design, rows A1-A10)

`css/cgpt.css` (loaded last, after `css/theme.css`) carries the
neutral-token redesign. Colours, radii and fonts only through the
`css/theme.css` variables plus the `--pc-*` tokens defined there in
`css/cgpt.css` (light: text `#0d0d0d` on white, secondary `#5d5d5d`,
primary `#0d0d0d`, switch/focus blue `#0a78d1`; dark: text `#f0f0f0`
on `#171717`, secondary `#b4b4b4`, primary `#ffffff`). Start screen
budget: type sizes 24px (headline), 14px (body/controls/messages),
12px (secondary) — plus the composer textarea at 14px/20px; radii
9999px (pills/buttons), 10px (inputs/small buttons), 16px (panels/
menus/cards), 26px (composer). Extra themes (tokyo-night,
catppuccin-mocha, gruvbox-dark, monochrome) and accent overrides
keep working through the existing `data-theme`/`data-accent` model.

Reusable classes for the browser/skydive/shell branches (documented
contract, please use these instead of inventing new atoms):

- `.pc-row` + `.pc-row-copy` (`.pc-row-title`, `.pc-row-desc`) +
  `.pc-row-control` — settings row: title, one grey line, control right.
- `.pc-switch` (`button[role="switch"][aria-checked]`) — blue only
  here and on `:focus-visible`; syncs a hidden checkbox via
  `data-pc-switch-for="<checkbox id>"`.
- `.pc-seg` / `.pc-seg-btn(.active)` — pill segmented control.
- `.pc-select` — native select at small-button radius.
- `.pc-menu` / `.pc-menu-item(.active)` — popover menu rows.
- `.pc-dialog` (`#pc-cmdk-backdrop`, `#pc-shortcuts-backdrop`) —
  centred dialog card (`max-height: calc(100vh - 40px)`).
- Buttons: `.btn.accent` (near-black/white primary, pill),
  `.btn.secondary`, `.btn.ghost`, `.btn.icon-only`.
- `.pc-kbd` — shortcut chip; `.pc-kbd-btn.listening` while rebinding.
- Panel views: `#split-split-view`, `#split-full-view`,
  `#split-fullscreen` toggle split/full/fullscreen on
  `#codeg-inspector` (`fullscreen` class = full view).

Where removed first-view controls went (nothing lost):

- Sidebar gear/routines/subagents rows → Workspace subnav, Plugins
  page, routines view, command menu (Ctrl+K).
- Sidebar filter box → revealed by the Search rail button.
- Theme/language footer controls → profile row expands
  `#sidebar-extra-controls`; full controls in Settings > Appearance.
- Topbar Chat/Workspace/Settings segment → removed; Settings is its
  own page (profile row / Ctrl+,), Workspace via its subnav.
- Emblem, quick rows, cwd/branch anchor, Enter hints on the empty
  chat → removed (reachable via Files view / settings / Ctrl+/).
- Attach-file paperclip → the `+` menu (`#pc-plus-popover`);
  `#attach-file-btn` kept (hidden) for existing JS.
- Separate effort chip → inside the one model control
  (`#model-control-btn`); `#effort-cycle` kept hidden for existing JS.
- Live-call (phone) button stays in the composer bar.
- Skydive button → beside the profile row (`#pc-skydive-sidebar-btn`,
  shown when the native control exists); `#skydive-btn` kept.
- Approval card → question + Always allow (remembers exact args) +
  Cancel (Esc) + Allow (Enter).

Command menu: `js/command-menu.js` (Ctrl+K / Ctrl+Shift+P defaults,
searchable list, arrow keys), shortcut list Ctrl+/ with click-to-
rebind bindings persisted in localStorage (`pc-keybindings-v1`).
