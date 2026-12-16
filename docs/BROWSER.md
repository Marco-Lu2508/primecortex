# Browser tools

PrimeCortex drives Chromium over raw CDP (no Playwright/Node). The
model-facing surface is ten `browser.*` tools. This note covers the
efficiency tools added in W5 T31 and the guards they share with the
single tools.

## Tool map

| Tool | Purpose | mutates | requires_approval |
|---|---|---:|---:|
| `browser.open` | Ephemeral session (+ shared live browser), optional URL; result carries the AX `state` (shared path) and a bounded `digest` | yes | no |
| `browser.open_profile` | Persistent named profile session | yes | yes |
| `browser.snapshot` | AX refs (`@e1`…) + visible text of the current page | yes (consent-reject click possible) | no |
| `browser.cua` | Human-like batched UI actions by AX index/coords/text/selector | yes | yes |
| `browser.run` | Ordered guarded actions in ONE call (≤ 12): `open`, `click` (text / role+name / selector), `fill`, `submit`, `wait_for`, `follow_link`, `extract` | yes | yes |
| `browser.wait` | Bounded condition wait on the open page: `text`, `selector`, `url_contains`, `url_changed`, `network_idle`; default 10 000 ms, max 30 000 ms | no | no |
| `browser.screenshot` | Page PNG to a workspace path | yes (writes file) | no |
| `browser.eval` | Raw JS escape hatch | yes | yes |
| `browser.close` | Close a session | yes | no |
| `browser.fetch` | One-shot rendered fetch (stateless) | no | no |

Prefer one `browser.run` call (or `browser.wait` for a single
delayed condition) over step-by-step open → snapshot → click
polling. `browser.run` stops at the first failure and returns
per-action status plus a bounded final extraction; later actions
are reported `not_executed`.

## Digest budget (`browser.open` / extraction)

The `digest` in an open result and the default `extract` result of
`browser.run` is capped twice (in the page JS and again in Rust):

- visible text: ≤ 2 000 chars
- links: ≤ 24, deduplicated by (href, text); text ≤ 80, href ≤ 300 chars
- forms: ≤ 6, fields ≤ 20/form (name ≤ 60, label ≤ 60, type ≤ 20 chars)
- same-origin frames: ≤ 4, text ≤ 600 chars each (cross-origin
  frames report `same_origin: false` and no text)

All page-controlled strings are control-char redacted and the
payload is marked `untrusted_page_content`. Table extraction is
bounded separately (≤ 80 rows, ≤ 20 cells/row, ≤ 140 chars/cell);
text/selector extraction ≤ 8 000 chars.

## Guards (identical for `browser.run` and the single tools)

- **Navigation:** every URL (`open`, `follow_link` hrefs) goes
  through `parse_http_url` + `guard_url_with_allowlist` with the
  session's exact-origin private allowlist. A refused navigation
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

## Smart-profile prefetch

Under the Smart profile the browser family is deferred behind
`tool_search`. When a user turn contains an `http(s)://` URL, the
turn start pre-activates `browser.open`, `browser.run`,
`browser.wait`, `browser.snapshot`, `browser.cua`,
`browser.screenshot`, `browser.close` and `browser.fetch`, so the
first request already advertises them and no model step is spent
on `tool_search`. `browser.eval` and `browser.open_profile` stay
deferred. Measured with the AUDIT snapshot
(`desc_chars + params_chars`, 2026-12-16): the prefetched family
costs 14 599 chars (≈ 3 650 tokens at 4 chars/token); the full
Rich prefix is 45 235 chars over 53 builtins, so a URL turn under
Smart still defers ≈ 30 636 chars (≈ 7 660 tokens) of schemas —
and saves one `tool_search` round-trip (a full model step) on
every browser task. Turns without a URL activate nothing.
