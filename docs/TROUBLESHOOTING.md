# Troubleshooting

## Browser does not start in a container

Symptom: `browser.fetch`, `browser.open`, the Live Browser, or
`primecortex doctor` reports that Chromium exited before its
debugging endpoint answered, with exit status 134 and a hint like:

> Chromium has no usable sandbox in this environment (typical in
> containers without unprivileged user namespaces). Fix: enable user
> namespaces, or run the browser as root inside the container, or
> set PRIMECORTEX_CHROMIUM_NO_SANDBOX=1 only when the
> container/VM itself is your isolation boundary.

The error also includes the last part of Chromium's own stderr
(FATAL … No usable sandbox!), so the cause is never a bare timeout
any more. PrimeCortex never adds `--no-sandbox` automatically: the
flag is passed only when running as root (Chromium's sandbox
cannot engage for root either) or when you explicitly opt in.

Fixes, in order of preference:

1. Enable unprivileged user namespaces for the container (the
   usual Docker/Kubernetes default seccomp and namespace setup is
   what blocks Chromium's sandbox for non-root users).
2. Or run the browser process as root inside the container.
3. Or, only when the container/VM itself is your isolation
   boundary, opt in explicitly:

   ```sh
   PRIMECORTEX_CHROMIUM_NO_SANDBOX=1 primecortex doctor
   ```

Run `primecortex doctor` to check this environment directly: its
`browser:` line reports the binary it found, then makes one real
headless launch with the production argv and prints `ok (<ms>)`,
or the classified hint above when the launch fails.

Other launch failures are classified the same way:

- **Missing system library** — Chromium's stderr says
  `error while loading shared libraries: <library>: …`; install
  the package providing the named library, then retry.
- **No display** — `Missing X server` / `cannot open display`:
  run headless, set `DISPLAY` to a running X server, or start
  Xvfb and set `DISPLAY` (for example `DISPLAY=:99`).
- **Chromium not found** — set `PRIMECORTEX_CHROMIUM=/path/to/chromium`
  to a local Chromium/Chrome binary.

## Browser language

The browser's language (`--lang` and `Accept-Language`) follows
the operator, resolved in this order:

1. `PRIMECORTEX_BROWSER_LANG` (for example `fr-FR`),
2. the configured UI language in `<data_dir>/harness.json`,
3. `LC_ALL`, then `LANG` (POSIX forms such as `de_DE.UTF-8`
   become `de-DE`),
4. `en-US`.

Tags are validated as plain BCP-47 (ASCII letters/digits/hyphen,
at most 35 characters); anything else is ignored and resolution
falls through to the next source, ending at `en-US`. The
`Accept-Language` list is `<tag>,<primary>;q=0.9,en-US;q=0.8,en;q=0.7`
with duplicates removed — for `en-US` that is `en-US,en;q=0.9`.

## Browser refuses a local development server

Symptom: `browser.open`, `browser.cua`, or `browser.fetch` refuses
`http://localhost:3000` (or a loopback/LAN address) with an SSRF
guard error.

In the web and desktop app the agent asks for such an address like
for any other site, and with full access it just opens it. The
refusal there means that the site is blocked in Settings > Browser
or that the question was declined.

Without the app (CLI, headless) the refusal is the default policy,
because a prompt-injected page could otherwise steer the browser at
internal services. When the target is *your own* dev server or fixture server, opt
in to the exact origin explicitly:

```sh
PRIMECORTEX_BROWSER_ALLOW_ORIGINS=http://localhost:3000 primecortex …
```

Multiple origins are comma-separated. The rules are exact on
purpose:

- Origins are `scheme://host:port` (http/https only; the default
  port may be omitted). No wildcards, no paths, no public hosts:
  the host must be exactly `localhost` or a literal
  loopback/private IP. Malformed entries are rejected with an
  error naming the entry.
- Matching is exact after case/default-port normalisation:
  listing `http://127.0.0.1:3000` does **not** allow
  `http://localhost:3000`, another port, or the `https` scheme —
  list each origin you mean.
- The allowlist applies consistently at the start-URL guard, to
  every request inside the renderer (redirects and subresources
  included), and at the filtering proxy, so a redirect from an
  allowlisted origin to a different private origin stays blocked.
- With the variable unset (the default), nothing changes: private
  and loopback targets stay refused. The opt-in exists so an
  operator can point the agent at their own local server without
  weakening the guard for everything else.

## Agent loops on `tool_search` instead of calling the activated tool

Symptom (default Smart profile): `primecortex run` with a browser
task calls `tool_search` over and over ("browser open", "x",
"dummy", …), each result saying the tools are already active, and
the turn ends at the step limit with no answer.

Cause (fixed): the turn loop cached the advertised tool
definitions and only refreshed the cache when a hidden-deferred
count changed. Smart-profile deferred tools live outside the
registry layer that count covered, so activating `browser.open`
never refreshed the snapshot — the next request never advertised
the tool, and the model had no callable recipient to switch to.
The refresh now keys on a definitions fingerprint covering every
activation store, and the `tool_search` result names the exact
callable names plus a one-line call example for an unambiguous
best hit.

Backstop: a per-turn `tool_search` budget allows 3 consecutive
searches (no non-search call in between); further consecutive
searches are refused with a result naming the activated tools to
call now, and at 6 consecutive the turn aborts as a loop-guard
stop. If you still see a search loop, check the refusal text in
the transcript — it names what to call instead.

## Chromium processes left running after PrimeCortex exits

Symptom: after a `run`, bench, or web-server process exits,
Chromium trees (`primecortex-browser-<pid>-<port>`,
`primecortex-web-browser-<pid>-<port>` in their command lines,
parented to init) keep running and their scratch profile dirs
stay under the temp dir.

Cause (fixed): browser sessions live in a process-global
registry that is never dropped at process exit, and nothing
closed them at command end; killing only the Chromium leader
also orphaned its children. Sessions are now closed explicitly
at the end of `run`, `batch`, `bench harness` (per task and at
bank end), and the web server (plus a drop guard for panic
paths), and launches run in their own process group so the
whole tree is stopped before the profile dir is removed.
Failed launches reap the child and remove the ephemeral profile
dir on every error path too.

If you find leftovers from an older build, they are safe to
stop by pid and remove: the profile dirs are ephemeral scratch
(`primecortex-browser-*` / `primecortex-web-browser-*` under the
temp dir); persistent named profiles live under the data dir's
`browser-profiles/` and are not scratch.

## Turn stops with `output_truncated` or `degenerate_output`

Symptom: a turn ends without a clean finish and the outcome /
JSON `done` event reports `finish_reason` `output_truncated` or
`degenerate_output` (the bench row note shows the underlying
counters: `max_step_output_tokens`, `finish_length=<n>`,
`degenerate_aborts=<n>`, `truncation_recoveries=<n>`).

Meaning:

- `output_truncated`: model steps kept hitting the per-call
  output cap (default 16384 tokens; `--max-output-tokens` /
  `PRIMECORTEX_MAX_OUTPUT_TOKENS` / routing-config
  `max_output_tokens` override it, `0` = provider default — see
  `docs/CONFIG.md`). The first two length finishes per turn are
  recovered automatically: a batch truncated inside tool calls
  is never executed (the model is told to split large writes
  into smaller calls), and partial plain text is kept with a
  nudge to continue concisely. When a third step also hits the
  cap, the turn stops honestly instead of looping.
- `degenerate_output`: streamed output degenerated into
  repetition (same 4-word phrase, same line, or a long character
  run — thresholds in `docs/CONFIG.md`) twice in one step. The
  first trip aborts the stream, discards the degenerate tail,
  and retries the step once with a corrective note; the second
  trip stops the turn. Partial text before the repetition start
  is kept in the transcript.

Fixes: raise `--max-output-tokens` if legitimate single calls
need more room (or set `0` for the provider default); if the
same prompt degenerates repeatedly, shorten the task or split
large writes into smaller tool calls — the recovery message in
the transcript names the cut size (`your output was cut at N
tokens`).
