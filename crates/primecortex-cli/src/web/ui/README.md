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
