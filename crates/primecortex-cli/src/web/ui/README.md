# Web UI assets (T6 split)

The former single-file `web/index.html` (9,228 lines) is split into
embedded, no-build-step ES modules:

- `index.html` — markup shell only. No inline `<script>`, no inline
  `<style>`, no inline event handlers. Loads stylesheets and one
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
- Served by `web/routes/assets.rs` (`GET /ui/{*asset}`, allowlist
  match over `include_str!` bodies) and the shell via the existing
  `GET /` route. Asset bodies are public code (no secrets); `/api/*`
  stays token-gated as before.

## Security hardening in this split (finding C11, client side)

- `escapeHtml` (in `js/markdown.js`) now escapes `& < > " ' \``.
- `safeUrl` (same file) restricts URLs placed in `href`/`src`
  attributes to `http(s)`, protocol-relative, root-relative, and
  plain relative references; every other scheme becomes `#`.
- The `window` `message` listener in `js/plugins-oauth-done.js`
  ignores events whose `event.origin` is not
  `window.location.origin`.
- All former inline `onclick=` templates (inspector buttons,
  code-block Copy buttons, provider-retry button, media lightbox
  images) became `data-*` hooks wired with `addEventListener`
  (delegation where content is re-rendered).

## Remaining inline styles

Server-rendered/JS-templated fragments still carry `style="…"`
attributes (hundreds, mostly layout of dynamically generated cards,
terminal cell colours, cursor transforms). These are generated from
code, not user HTML, and do not require `script-src 'unsafe-inline'`;
a `style-src 'unsafe-inline'` (or a future migration to classes)
remains necessary. CSP for scripts can now be `script-src 'self'`
with no inline-script exception (T8A owns the header).

## Regeneration

The split was produced by exact line-range extraction from the
pristine monolith plus the mechanical rewrites documented in each
module header and this file. Treat `js/*.js` as source: edit here,
not in any remaining monolith copy.
