# Browser tools

PrimeCortex drives Chromium over raw CDP (no Playwright/Node). The
model-facing surface is eleven `browser.*` tools. This note covers the
efficiency tools added in W5 T31/T34 and the guards they share with the
single tools.

## CDP transport: pipe by default, TCP by opt-in (B6)

Every Chromium PrimeCortex launches itself (`browser.open`,
`browser.open_profile`, the web-UI live browser, `browser.fetch`, and
the `doctor` probe) speaks CDP over `--remote-debugging-pipe` by
default: NUL-delimited JSON over inherited file descriptors 3/4, so
there is **no listening debugging port** — no other local process can
discover and drive the browser (or its persistent profile); only the
child we spawn inherits the fd pair. Page commands ride a flattened
session (`Target.attachToTarget`); tab operations use CDP `Target.*`
calls.

The loopback TCP port (`--remote-debugging-port`, WebSocket) is an
explicit operator opt-in, switched at runtime with
`PRIMECORTEX_BROWSER_CDP_TRANSPORT=tcp` (`pipe` is the default on
Unix; any other/unset value also takes the default). TCP is also the
transport for *attach mode* — connecting to an already-running
browser by ws URL (per-target tab attaches and OOPIF evals under TCP,
fake/test sessions) — and the only transport off Unix (Windows
included; the pipe needs Unix fd inheritance). Switching to TCP
re-exposes an unauthenticated loopback debugging port for the
lifetime of each launched browser: use it only on hosts where a
loopback port is acceptable, e.g. to validate a Chromium build
against the pipe path.

## Tool map

| Tool | Purpose | mutates | requires_approval |
|---|---|---:|---:|
| `browser.open` | Ephemeral session (+ shared live browser), optional URL; result carries the AX `state` (shared path) and a bounded `digest` | yes | no |
| `browser.open_profile` | Persistent named profile session | yes | yes |
| `browser.snapshot` | AX refs (`@e1`…) + visible text of the current page; same-origin `[frame …]` blocks inline in `text` plus a `frames` field when present | yes (consent-reject click possible) | no |
| `browser.cua` | Human-like batched UI actions by AX index/coords/text/selector; the result also carries the bounded page `digest` (except on handoff/hard-error) | yes | yes |
| `browser.run` | Ordered guarded actions in ONE call (≤ 12): `open`, `click` (text / role+name / selector), `fill`, `submit`, `wait_for`, `follow_link`, `extract` | yes | yes |
| `browser.wait` | Bounded condition wait on the open page: `text`, `selector`, `url_contains`, `url_changed`, `network_idle`, or visible-text `change` (+ `stable_ms`, `ignore_selector`); default 10 000 ms, max 30 000 ms | no | no |
| `browser.find` | Bounded same-origin site search (BFS over GET links, ≤ 25 pages / ≤ 3 hops); returns matches with snippets and link paths | no | no |
| `browser.screenshot` | Page PNG to a workspace path | yes (writes file) | no |
| `browser.eval` | Raw JS escape hatch | yes | yes |
| `browser.close` | Close a session | yes | no |
| `browser.fetch` | One-shot rendered fetch (stateless) | no | no |

Prefer following a digest/`follow_link` URL, one `browser.run` call
(or `browser.wait` for a single delayed condition, `browser.find`
for site search) over step-by-step open → snapshot → coordinate-click
polling; `browser.cua` coordinate clicks are the fallback for canvas
or non-DOM UIs. `browser.run` stops at the first failure and returns
per-action status plus a bounded final extraction; later actions
are reported `not_executed`.

## Default session (W5 T36)

Every `browser.*` tool (open, run, wait, find, snapshot, cua,
screenshot, close, eval, open_profile) shares one default-session
resolver. Without `session`, a tool uses the turn's last-used
browser session for that agent session (recorded by `browser.open`,
`browser.open_profile` and every successful owned access), else a
session registered under the agent session id, else the `"shared"`
session, else a `NotFound` error naming `"shared"` — the session
`browser.open` would create. An explicit `session` always wins.
`browser.open` without `session` creates/reuses `"shared"` (as
before) and records it; `browser.open_profile` without `session`
launches under the agent session id and records that. Ownership
is still enforced: resolving to a key never serves another agent
session's browser.

### Several chats at the same time

`"shared"` belongs to the first chat that works in it, until it is closed
or has been unused for the idle limit. Every further chat gets a session
under its own id, with its own connection, pointer and page state:

- **With full access:** a tab of its own in the person's browser, with the
  same logins.
- **Without it:** a private browser of its own.
- **Desktop app:** every chat has its own tab from the start. The tab of the
  chat on screen comes to the front; tabs of other chats keep running
  behind it as long as their agent works, and pause afterwards.

Mouse and keyboard of the computer exist once: while one chat uses
`computer.use`, another one gets `"status": "busy"`.

This fixes the live-trace mismatch on c5b003a, where
`browser.open {url}` returned `reused_shared: true, session:
"shared"` but the following calls defaulted to the agent session
id and failed:

```text
browser.snapshot  -> browser session "a21d3849-…" not found (open one via browser.open …)
browser.wait {change:true} -> browser session "cf112de4-…" not found
```

Argument keys are tolerant on every browser tool and on
`browser.run`/`browser.cua` action objects: surrounding whitespace
and trailing `:` are trimmed from keys before validation, so the
live-trace object `{"change:": true, "text:": "Loading",
"timeout_ms:": 30000, "type": "wait_for"}` parses as `change`,
`text` and `timeout_ms`. Genuinely unknown keys on read-only
surfaces (`extract`, `wait_for`, `browser.wait`, `browser.find`,
`browser.snapshot`) are ignored since W5 T38: the action runs
with defaults and the result carries
`warnings: ["ignored unknown argument(s) …; allowed keys: …"]`,
so a corrupted key on a read-only call no longer costs a whole
model step. Unknown keys on mutating actions/tools (click, fill,
submit, open/goto navigation, `browser.cua`) still halt/error
with the allowed-key list. On `browser.run` the error names the
allowed keys for that action type only (for example `click`:
`type, text, role, name, label, selector, target`), never the
union of every action's keys; the `actions` schema likewise
documents `wait_for` `change`/`stable_ms`/`ignore_selector`/
`timeout_ms` with one-line examples per action type.

Every `browser.wait` result and every `wait_for` action entry in
`browser.run` now also carries the bounded current page `digest`
(same caps as the `browser.open` digest), satisfied or not. On a
`change` timeout the result adds a `hint`: the page text did not
change during the wait, and the content may already have been
present before the wait — the trace case was
`browser.wait {change:true, session:"shared", timeout_ms:30000}`
returning `changed:false, delta:"", satisfied:false,
waited_ms:30002` with no page text at all, even though the notice
was already in the earlier `browser.open` digest.

## Digest budget (`browser.open` / extraction)

The `digest` in an open result and the default `extract` result of
`browser.run` is capped twice (in the page JS and again in Rust):

- visible text: ≤ 2 000 chars (rendered with light markdown
  structure, see next section)
- links: ≤ 24, deduplicated by (href, text); text ≤ 80, href ≤ 300 chars
- forms: ≤ 6, fields ≤ 20/form (name ≤ 60, label ≤ 60, type ≤ 20 chars)
- same-origin frames: ≤ 4, text ≤ 600 chars each (cross-origin
  frames report `same_origin: false` and no text)

All page-controlled strings are control-char redacted and the
payload is marked `untrusted_page_content`. Table extraction is
bounded separately (≤ 80 rows, ≤ 20 cells/row, ≤ 140 chars/cell);
text/selector extraction ≤ 8 000 chars. `browser.cua` results also
carry this bounded `digest` after a successful batch (not on
handoff or hard-error), so a click result names the next action
without a follow-up snapshot; `browser.snapshot` inlines the same
same-origin `[frame …]` blocks in its `text` and reports them in a
`frames` field, and the `browser.open` `full` AX `state` appends
them too, so `state`, `snapshot` and `digest` agree on iframes.

## Structured digest text (W5 T38)

Digest text is rendered page-side (and in the fake-CDP harness)
as light markdown instead of flat `innerText`, with the same
caps as above (char-boundary safe in JS and again in Rust):

- `#`…`######` for `<h1>`–`<h6>`
- `- ` for list items
- `> ` for blockquotes
- table rows as `| a | b |`
- `[button: Label]` for buttons that are not links

A page whose still-loading paragraph sits next to the arrived
heading therefore reads as structure, not as one flat blob:

```text
# Depot notice

Loading the notice…

## Morning ferry at dawn

- Sail at six
> Harbour code 4821
| Route | Time |
| North | 06:00 |
[button: Continue]
```

The `##` line is visibly a heading (present content), while the
plain `Loading…` line is an ordinary paragraph — the model no
longer has to guess which lines are the answer. The same
rendering applies wherever page text is produced for the model:
`browser.open` and cached digests, `browser.wait` digests and
`wait_for` change deltas, `browser.run` `extract` (text /
selector / frames kinds), `browser.snapshot` text, and the page
text behind `browser.find` match snippets.

## Result shapes (W5 T41)

`browser.open`, `browser.run` (final extraction and `wait_for`
entries) and `browser.wait` shape their page payload with
`PRIMECORTEX_BROWSER_RESULT_SHAPE` (env) or the equivalent
`browser_result_shape` key in `<data_dir>/harness.json`
(top-level, or nested as `browser.result_shape`; env wins).
Accepted values:

| Value | Payload |
|---|---|
| `full` (default) | Today's payload, unchanged: AX `state` + bounded `digest` + the long `hint` (`browser.open` shared path; the hint says to act on a complete digest directly, poll only for missing content) |
| `lean` | `digest` only — no AX `state`, no `hint` — plus `url`/`title`/`session` and the safety fields `untrusted_page_content`, `captcha_detected`, `consent_banner` (when detected) and `warnings` (when present) |
| `outline` | An AX-style outline string instead of the digest, no `hint` |
| `full+hint`, `lean+hint`, `outline+hint` | The base shape plus a one-line hint (≤ 120 chars) emitted only when the page text is empty or whitespace; on `full` the short hint replaces the long one |

Unknown values fall back to `full` and add a `warnings` entry
naming the bad value and the accepted list.

The `outline` is one line per AX node within the digest caps
(≤ 150 nodes, ≤ 4 000 chars total):

```text
heading "Slow Post Arrives At Dawn" [level=2] [#1]
link "Next page" [href="https://example.com/next"] [#2]
textbox "Query" [field name="q" type="search"] [#3]
```

Roles use the names `browser.run` resolves (`textbox`,
`searchbox`); links carry their `href` from the digest, headings
their level, and form fields the digest field `name`/`type`.
`[#id]` is the numeric id in the session's stored AX snapshot,
so outline refs drive `browser.cua` clicks directly, while
role+name and field name drive `browser.run` click/fill.
Same-origin frame text appears inline at the end of the outline
under `[frame <src-path>]` … `[/frame]` markers (≤ 4 frames,
≤ 600 chars each, as in the digest).

In `full` and `lean`, same-origin frame text is also inlined
into `digest.text` at the frame's position, between the same
`[frame <src-path>]` … `[/frame]` markers, in addition to
`digest.frames`; the shared ≤ 2 000-char text cap still applies.
Cross-origin frames are never inlined. In the `full` open shape the
AX `state` appends the same frame blocks, and `browser.snapshot`
carries them in `text` plus a `frames` field (W6 T59 parity).

The default stays `full` in this branch; the default is switched
only from measured live runs per shape.

## Guards (identical for `browser.run` and the single tools)

- **Navigation:** every URL (`open`, `follow_link` hrefs) goes
  through `parse_http_url` + `guard_url_with_allowlist` with the
  session's private allowlist: fixed exact origins, plus what the
  person allowed the chat (full access, or a yes to that host). The
  lookup happens per request, so it follows the access mode at once.
  A public-looking name may resolve to a private address only with
  full access (DNS rebinding). A refused navigation
  halts the batch with `blocked: true` and executes nothing.
- **Consent:** after navigations the env consent policy
  (`PRIMECORTEX_BROWSER_CONSENT` = report | reject | off) runs
  exactly as in `browser.open`/`browser.cua`: accept is never
  clicked automatically; only RejectOnly may click one
  reject-labelled button. An explicit user instruction to accept
  is carried out through the normal click path.
- **Irreversible actions:** click/fill/submit/follow labels run
  through `gate_click`; labels matching
  submit/pay/delete/send/publish/grant halt the batch with
  `needs_confirmation` and the action is not executed.
- **Approval:** `browser.run` is approval-gated like
  `browser.cua` (`requires_approval: true`, `mutates: true`).
- **Redaction:** extracted text passes `strip_control_chars` and
  the caps above.

Fake-CDP parity tests (`run_guard_tests`) prove a gated click, a
gated submit, a private-origin open and an accept banner behave
the same through `browser.run` as through `browser.cua` /
`browser.open` / `browser.snapshot`.

## Wait for change and honest `network_idle` (W5 T34)

`browser.wait {change: true}` (and the `wait_for` action) captures
the page's visible text (main document plus same-origin frames,
minus any `ignore_selector` subtree, ≤ 50 000 chars) at call start
and returns when the text differs and then stays unchanged for
`stable_ms` (default 300, max 5 000), or when the bounded timeout
expires. The result carries the bounded new-text `delta`
(≤ 4 000 chars, changed lines only), so content that was unknown
in advance arrives in the same step. Every wait result (and every
`wait_for` action entry) also carries the bounded current page
`digest`; on a `change` timeout it adds a `hint` that the page
text did not change during the wait (W5 T36, see "Default
session" above). A ticking clock is excluded
with `ignore_selector`; without it, continuous change simply never
stabilises and the wait times out honestly.

`network_idle` means what it says: no request in flight and no
CDP Network event for the `stable_ms` quiet window (the reader
task tracks `requestWillBeSent` / `loadingFinished` /
`loadingFailed` per connection; entries older than 30 s are
pruned). Only when no Network event was ever seen does it fall
back to `readyState === 'complete'`, and the result labels that
fallback with `idle_via_events: false` (event-based idle reports
`idle_via_events: true`).

## Bounded site search (`browser.find`, W5 T34)

`browser.find {query, start_url?, max_pages ≤ 25, max_depth ≤ 3}`
breadth-first searches same-origin links from the current page
or `start_url`: GET navigation only (never a button click, never
a form submission, never another origin). It returns at most
5 matches (URL, title, ±120-char snippet, link path), stops early
at the match cap, and reports `visited`, `blocked_links` and
`cross_origin_links`. Every start/link URL passes the same
guard as `browser.open` (a blocked start errors identically and
nothing is fetched; blocked links are counted and skipped) and
the consent policy runs after each navigation without ever
auto-accepting. Pages are rendered in the session, so JS pages
search like static ones. The session tab returns to the start
URL afterwards (best effort). Declared read-only:
`mutates: false`, `requires_approval: false`.

## Repeated-open digest cache (W5 T34)

Re-opening the same URL while still on that page returns the
cached bounded digest (`cached_digest: true` on `browser.open`,
`cached: true` on a `browser.run` open action) instead of a full
reload, provided the visible-text hash still matches. The cache
holds at most 8 digests per session (oldest evicted first) and
is cleared by mutating side effects (click / fill / submit
through `browser.run`, any `browser.cua` call); a text change
also misses by hash revalidation.

## Smart-profile prefetch

Under the Smart profile the browser family is deferred behind
`tool_search`. When a user turn contains an `http(s)://` URL, the
turn start pre-activates `browser.open`, `browser.run`, `browser.find`,
`browser.wait`, `browser.snapshot`, `browser.cua`,
`browser.screenshot`, `browser.close` and `browser.fetch`, so the
first request already advertises them and no model step is spent
on `tool_search`. `browser.eval` and `browser.open_profile` stay
deferred (measured 2026-12-16: adding `browser.find` costs
1 683 serialized chars ≈ 420 tokens at 4 chars/token; the whole
prefetched family serialized to 18 667 chars ≈ 4 670 tokens
at the same measurement). A URL turn under
Smart still defers the remaining builtin schemas —
and saves one `tool_search` round-trip (a full model step) on
every browser task. Turns without a URL activate nothing.

In the web and desktop chat one browser tool is there from the first
request, with or without a URL: `browser.open` with full access,
`browser.open_profile` otherwise. The desktop app adds `desktop.skydive`
and `computer.use`. "Open my mail" contains no URL, and a model that has to
search for the tool first may claim success without opening anything.

## Built-in browser parity (rows B1–B13)

The desktop app's WebView2 tabs and the backend-launched Chromium
(panel/screencast and headless sessions) share one backend store,
`<data_dir>/browser-data.json` (history capped at 5,000 rows /
4 MiB; the oldest rows fall off):

- **Address bar (B1).** Typing suggests pages from the person's
  own history (`GET /api/browser/history`); with no match the last
  row searches Google. Only user-profile visits are recorded —
  private agent tabs never write to the person's history.
- **Settings > Browser (B2).** Search/reopen/delete history
  entries and clear by time range (`hour`/`day`/`week`/`month`/
  `all`) and type. Clearing history happens in the backend store;
  on Windows the shell additionally clears profile data
  (cookies/cache/storage kinds) through
  `ClearBrowsingDataInTimeRange` on the WebView2 profile.
- **Downloads (B3).** Default folder is the system Downloads
  folder; Settings can pick another folder, reset it, or turn on
  "ask where to save" (native shell save dialog; headless Chromium
  always uses the configured folder). Headless sessions save via
  `Browser.setDownloadBehavior`.
- **Agent site permissions (B4).** Browse / Download / Upload
  defaults (`ask` / `always` / `block`) plus per-site exceptions.
  Enforcement is in the backend for every agent path — tool
  navigations, redirects and click-away main documents (CDP Fetch
  guard in the reader, the page waits for the answer), new tabs,
  downloads, and uploads (`DOM.setFileInputFiles`). "Once" lasts
  until the user's next message. The prompt offers once / this site /
  all sites / decline. Full access skips every question but a blocked
  site stays blocked. Page text can never grant a permission:
  answers come only from the person (settings or the approval
  card, `POST /api/sessions/:id/approve` with `browser_answer`).
- **History search (B5).** `browser.history_search` asks every
  time (once/decline only, never "always") unless full access is on,
  and returns at most 10
  title/URL matches.
- **Sensitive actions (B6).** Submitting, buying, changing
  permissions and deleting ask inline before the click runs, except
  with full access (label gate in `browser_guard` + `browser_perm::confirm_sensitive`);
  declining halts the batch without executing.
- **Annotate / Adjust (B7/B8).** The editor is drawn **inside the
  page** through CDP (`Runtime.evaluate` of a DOM-only script,
  Trusted-Types safe), above the native stage — a native view
  paints over all app HTML, so shell-side popovers would hide.
  Click an element or drag an area, comment, optionally Adjust
  font/text/spacing/colour with live preview; the annotation
  (selector, text, box, cropped screenshot, old→new style values)
  attaches to the next message. On the web screencast path the
  same CDP injection works; picking on the canvas is the fallback.
- **Developer mode (B9).** Off by default. `browser.eval` (full
  CDP) needs the master switch plus a per-site approval (or the
  site's standing CDP approval in Settings), or full access. On Windows the shell
  also opens DevTools on the active tab. Without a web/desktop
  layer (CLI/headless) eval keeps its tool-level approval only.
- **Site tools / WebMCP (B10).** Implements the WebMCP Draft
  Community Group Report, **22 December 2026**
  (<https://webmachinelearning.github.io/webmcp/>): discovery via
  `document.modelContext.getTools()`, execution via
  `tool.execute(input, {signal})`, registration shape
  `window.toolManager.registerTool({name, naturalLanguageProperties:
  {title, description, inputSchema, outputSchema, annotations},
  execute}, {signal, exposedTo})`. The address bar shows a ⚙
  button when the page offers tools; `browser.site_tools` lists
  and calls them. Consequential tools ask first. Descriptions and
  results are untrusted page content.
- **Take over / return (B11).** "Take over" in the browser panel
  pauses agent steps on that tab (`browser.cua`/`browser.run`
  refuse with a clear reason) until "Return control".
- **Sign-in (B12).** When a page wants a login, the agent hands over
  with `mark_handoff` and `sign_in: true` (a visible password field is
  enough). A card asks the person to sign in on the page. Until they
  press "I'm done", no browser tool reads that site: no screenshot, no
  text, no field values. Then the same call goes on. Stopping the turn
  ends the pause. The model never sees the password.
- **Shortcuts (B13).** Ctrl+T, Ctrl+W, Ctrl+Shift+T (reopen closed
  tab), Ctrl+L, Alt+←/→, Ctrl+R, Ctrl+Shift+R (hard reload),
  Ctrl+Shift+C (copy URL), Ctrl+Shift+. (annotate). While a page
  has focus these arrive through WebView2
  `AcceleratorKeyPressed` in the shell; on the web path the panel
  handles the same keys itself.

**Linux / web without native tabs:** B1, B2 (history kinds),
B4, B5, B6, B9 (eval gate), B10, B11 and B12 work with the
Chromium the backend starts. Not applicable there: B3's native
save dialog (folder setting still applies), B7/B8's in-page
editor over a native stage (CDP injection still works, picking
falls back to the screencast canvas), B13's AcceleratorKeyPressed
path (panel keys instead), and profile-level data clearing
(native WebView2 only).
