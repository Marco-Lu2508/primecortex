# Threat model

Stand: 2026-12-15, checked against the tree (plus the wave-3 browser and
proactive work). This document states security properties as they are
implemented, with honest residual risks. It is not a marketing claim:
where isolation is policy-only, it says so.

## Assets and actors

- **Assets:** the operator's filesystem (workspace + home), API keys
  and provider credentials in the environment, session/memory stores
  in the data dir, MCP server credentials, and the integrity of tool
  outputs fed back to the model.
- **Actors:** the model (untrusted text that can request tools), tool
  outputs / web content (untrusted input that can prompt-inject),
  MCP servers (semi-trusted, operator-configured), and local users of
  the same machine (out of scope beyond UID separation).

## Controls (implemented, with the enforcing code)

### Approval fail-closed

- Tools marked `requires_approval` (`shell.run`, `shell.open/write`,
  `git.commit`, `code.exec`, PTY writes) go through the guardrail +
  approver seam (`primecortex-core::guardrails` +
  `agent::AsyncApprover`/`Approver`). **No approver attached ⇒ deny**
  (deny-by-default): the core loop refuses gated tools instead of
  running them.
- CLI: `approver_for()` (`crates/primecortex-cli/src/main.rs`) —
  `--approve-all` allows all gated tools, `--deny-gated` denies, and
  the default is an interactive terminal prompt on a TTY and silent
  deny otherwise (headless-safe). `--autonomous` does **not** change
  this: an autonomous run without `--approve-all` still denies gated
  tools.
- ACP: permission round-trips (`allow_once`/`reject_once`) through
  the host (Dirigent). Each wait is bounded by
  `DEFAULT_PERMISSION_TIMEOUT` (600 s, `primecortex-acp` `server.rs`
  `BridgeState`): an absent answer, a session cancel/close, or a
  timeout drops the waiter as a rejection (deny-by-default) — a host
  that never answers cannot hang the turn or the ACP process forever.

### Env scrubbing + secret redaction

- Children (`shell.run`, PTY, `code.exec`) receive a **scrubbed**
  environment: `scrubbed_env()` (`primecortex-tools::builtins::shell`)
  drops secret-looking keys (`*KEY*`, `*TOKEN*`, `*SECRET*`,
  `*PASSWORD*`, `*PASSWD*`, `*CREDENTIAL*`, `*PRIVATE*`, `*AUTH*`,
  `*SESSION*`, plus all `PRIMECORTEX_*`/`DIRIGENT_*` internals) so
  `PRIMECORTEX_API_KEY` never reaches a child process. The same
  `is_secret_key` definition is shared with redaction, so the two
  policies cannot drift.
- Tool outputs are **secret-redacted fail-closed** before they enter
  conversation history (`primecortex-core::redact`:
  `redact_str`/`redact_value`, applied by the loop even with default
  no-op hooks — `agent.rs` test `tool_output_secrets_are_redacted_before_history`).
  `PostToolUse` hook replacements are redacted too
  (`RedactingHook`), so a hook cannot smuggle credentials back in.
- Provider keys are read from env-named variables only (routing
  configs name the variable, never hold the secret) and are never
  logged (`pick_provider_for_role`/`live_config` keep keys out of
  print paths; `doctor` reports presence, not values).

### SSRF guard with DNS pinning

- `web.fetch`/`web.search` resolve each hop's hostname **before**
  connecting (`primecortex-tools::builtins::web_http::DnsResolver`
  seam); **every** resolved address must be global — one
  private/loopback/link-local answer poisons the whole hop — and the
  connection is forced onto a checked address via reqwest
  `resolve_to_addrs` (Host/SNI intact). There is no
  check-vs-connect rebinding race.
- Ports 80/443 only, unless the chat has full access.
- Full access lifts the private-network guard for `web.fetch` and the
  browser tools of that chat: a page the agent reads could then steer
  it at internal services. Without it, the person agrees per host, and
  a public name that resolves to a private address stays refused where
  the filtering proxy is used.
  Redirects (default 5, max 20), body size (default 1 MiB, max
  16 MiB) and timeout (default 20 s, max 120 s) are capped.
- Residual risk (documented, unchanged in kind): `browser.*` guards
  at the URL level only. The CDP Fetch interception
  (`browser_guard::fetch_verdict`) re-decides **every** HTTP(S)
  request inside Chromium — page navigations, redirects and
  subresources — before it proceeds, and blocks non-http(s) schemes;
  the start URL is guarded before launch as before. DNS rebinding
  is pinned at the filtering forward proxy for proxied TCP traffic
  (the address validated is the address dialled; Chromium never
  resolves a proxied hostname itself); the residual is non-TCP
  bypass (QUIC is disabled on proxied launches) and any traffic a
  future non-proxied scheme might carry. Persistent browser profiles
  need approval via `browser.open_profile` and are confined to named
  profiles (`1–64` chars of `[A-Za-z0-9_-]`) under the data dir's
  `browser-profiles/` folder; `browser.open` stays ephemeral-only.
  Chromium's own sandbox is never disabled automatically:
  `--no-sandbox` is passed only as root or on the explicit
  `PRIMECORTEX_CHROMIUM_NO_SANDBOX=1` opt-in (containers whose
  user-namespace setup blocks the sandbox, where the container
  itself is the boundary); launch and `doctor` diagnostics explain
  this when Chromium dies with `No usable sandbox`.
- **CDP transport (B6).** Launched Chromium is driven over
  `--remote-debugging-pipe` (fds 3/4) by default — no listening
  debugging port exists for another local process to seize and drive
  the browser or its persistent profile. The loopback TCP debugging
  port is an explicit operator opt-in
  (`PRIMECORTEX_BROWSER_CDP_TRANSPORT=tcp`, also the attach-mode and
  non-Unix transport) and reintroduces that unauthenticated-port
  exposure for the browser's lifetime; see `docs/BROWSER.md` §CDP
  transport.
- **Operator opt-in for private browser targets (exact origins
  only).** The guards above refuse loopback/private targets by
  default, which also refuses the operator's own dev server
  (`http://localhost:3000`) and loopback fixture servers. An
  operator may opt in to *exact* origins
  (`PRIMECORTEX_BROWSER_ALLOW_ORIGINS`, comma-separated
  `scheme://host:port`; host must be exactly `localhost` or a
  literal loopback/private IP; wildcards, paths and public hosts
  are rejected). Matching is exact after case/default-port
  normalisation — `127.0.0.1:3000` does not cover `localhost`,
  another port, or the other scheme — and the same list is
  consulted at the start-URL guard, per request in the renderer
  (redirects/subresources re-decided via
  `browser_guard::fetch_verdict_for`), and at the proxy's
  connect-time check (a literal entry dials only that literal; a
  `localhost` entry requires loopback answers). In-process
  callers (the harness bench) register the list per tool-session
  instead of using env, so parallel runs cannot leak origins.
  Why exact-only: a broader pattern (host suffix, port range)
  would let a page reach neighbouring internal services the
  operator never named; the opt-in should name precisely the
  origin being trusted. Default remains empty (deny).

### Browser consent banners — reported, never auto-accepted

- The browser harness never clicks an accept/agree/allow button on
  the operator's behalf. Consent banners are detected (main DOM,
  shadow roots, child frames, OOPIF targets) and reported in the
  observation as `consent_banner` buttons (`label`, `kind`, `ref`)
  so the model acts only through the normal click path with its
  existing confirmation gate. `PRIMECORTEX_BROWSER_CONSENT` selects
  `report` (default: click nothing), `reject` (click exactly one
  reject/necessary-only-labelled button, recorded as
  `action: "rejected"`), or `off` (no detection); unknown values
  fall back to `report` with a one-time warning. Residual risk,
  unchanged: a model (or prompted page) can still talk the operator
  into approving an accept click through the normal tool approval
  path — consent remains the operator's decision point.

### Sandbox (`code.exec`) — real isolation, honest limits

`code.exec` resolves a backend in order (`code_exec.rs::resolve_backend`),
probing the host at runtime; nothing runs without a probed backend:

1. **Operator launcher** `PRIMECORTEX_CODE_SANDBOX` (must exist on disk;
   a configured-but-missing path is a hard `Unsupported`, never a
   silent downgrade to a weaker backend).
2. **Built-in `unshare`** user+mount+pid+net namespaces — only when
   `unshare -r -n true` probe succeeds. On the wave-6 dev host the
   probe fails with EPERM (user namespaces restricted), so this
   backend is honestly skipped there; on a host where it passes, the
   snippet runs in a fresh network namespace (`--net` omitted only
   with `allow_net=true`) and the loopback-listener test proves it
   cannot connect.
3. **Built-in `bwrap`** on `PATH` (`--ro-bind / /`, `--dev /dev`,
   `--proc /proc`, `--unshare-net` unless `allow_net`, workdir bind).
   `bwrap` is **not installed** on the dev host and is never installed
   by this code; while absent the backend reports `Unsupported`.
4. **Rlimit fallback** (only with `allow_net=true`): temp CWD +
   scrubbed env + `libc` `setrlimit` (`RLIMIT_CPU`, `RLIMIT_FSIZE`,
   `RLIMIT_NPROC` via raw FFI in `pre_exec`) + hard timeout +
   process-group kill. Reported as `isolation: "rlimit_fallback"` —
   never dressed up as full isolation.

Every backend keeps: approval-gated execution, a fresh temp working
directory per run (deleted afterwards), scrubbed env with
`HOME`/`TMPDIR` pinned inside the workdir, a hard wall-clock timeout
with process-group kill, and capped output (30 000 chars/stream).

**Sandbox boundaries (honest):**

- With `allow_net=false` (the default) the rlimit fallback is refused:
  network denial requires a namespace/launcher backend. Without any
  probed backend the tool returns honest `Unsupported` and runs
  nothing (proven by the loopback-listener test on this host).
- The fallback child still runs as the operator's UID: absolute-path
  reads of that UID's files are **not** blocked, there is no seccomp
  and no mount isolation. `allow_net=true` on the fallback is an
  explicit, approval-gated risk downgrade.
- Even unshare/bwrap backends are **not** a container/VM replacement
  for hostile code (no seccomp profile, `/proc` stays the host view
  under unshare). Treat `code.exec` as defence-in-depth, not proof of
  safety for adversarial snippets.
- `shell.run` and the PTY shell remain policy/approval-confined, not
  OS-sandboxed (stated in README; unchanged by wave 6). A malicious
  prompt that convinces the operator to approve `shell.run` can still
  run arbitrary shell — approval is the control there.

### Daemon / batch / wave surfaces (wave 6)

- `primecortex daemon`: detached child via `setsid`, PID file in the
  data dir, SIGTERM-then-SIGKILL stop. No socket, no IPC surface, no
  systemd dependency. The daemon's heartbeat turns run with **no
  approver attached** (gated tools denied). `daemon.pid` is trusted
  as the stop target — anyone who can write the data dir can point it
  at another PID; the data dir is operator-private by assumption.
- `primecortex batch`: prompts come from a local file the operator
  names; outputs are JSONL the operator routes, written in input
  order. No network beyond the configured provider.
- Wave messaging (`primecortex-orchestrate::messaging`): in-process
  bounded channels only; a full inbox drops with an honest
  `InboxFull` result instead of blocking or unbounded growth.
  Steering takes effect at turn boundaries (see `wave.rs` docs).

### Transcripts at rest (E19)

- Session transcripts strip media payloads by default: under
  `MediaPolicy::Strip` (the file-backed CLI default, opt out with
  `PRIMECORTEX_TRANSCRIPT_MEDIA=keep`) each stored media part is
  replaced by a text placeholder naming mime type, filename, decoded
  byte count and a SHA-256 prefix of the base64 payload text, so bulk
  base64 media bytes are not persisted in transcripts. A resumed or
  forked stripped session shows the placeholder; the bytes are gone
  by design. Store `.cdb` directories are tightened to `0700` on
  every open (best-effort, Unix). db files 0600 (CortexDB, separate
  change). Encryption at rest is explicitly deferred: key management
  for the whole CortexDB store is its own design task; stripping
  removes the bulk sensitive payload class (media bytes) today, and
  the remaining transcript text is protected by directory/file modes
  and UID separation only — no encryption is claimed.
- Directory-mode policy (E19, DB residual): CortexDB creates every
  new file (`LOCK`, `MANIFEST`, segments, snapshots, `COMMITSEQ`,
  hints) owner-only (`0600` on Unix) and never loosens a mode.
  Pre-existing files and the database *directory* mode are the
  creator's responsibility: `Db::open` does not chmod an existing
  directory or file (changing operator-set modes on open could
  fight deployment intent), so embedders who create the data dir
  should use `0700`. The session/memory stores additionally tighten
  their `.cdb` directory to `0700` on open (best-effort, Unix), as
  above. A read-only `Db::open` (`Options::read_only`) creates and
  modifies no file at all — no lock/seq creation, no mode changes,
  no manifest or log repair — see `docs/CONFIG.md`.

## Out of scope / known gaps

- Prompt injection via tool outputs/web content is mitigated by
  approval + redaction + output caps, not eliminated: a model that
  talks the operator into approving a dangerous tool call is the
  operator's decision point. Guardrails cap steps and repeats
  (`max_steps=25`, `max_repeats=3` defaults) but cannot judge intent.
- MCP servers are operator-configured code with the operator's
  privileges; `exposure = "direct"` tools run under the same approval
  policy as built-ins, deferred/codemode/hidden exposures are refused
  at registration time rather than half-wired.
- No OS-level sandbox for `shell.run`/PTY (policy only), no seccomp
  anywhere, no signed skill/model supply chain beyond crates.io
  checksums in `cargo deny`/lockfile.
