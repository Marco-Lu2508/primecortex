# PrimeCortex roadmap

Principle: every wave ends green (`fmt`, `clippy -D warnings`, `cargo test`)
and demonstrable from the CLI. Builders run as parallel subagent waves;
the lead integrates.

Stand for the Phase 2/3 sections below: `main` @ `60f5637` (2026-12-10),
i.e. after the platform, runtime, TUI, web, release and wave-4 surfaces /
hardening waves. **The `v0.1.0` tag (`bdbc159`) predates wave 4** — the
PTY/CDP/MCP-HTTP/SSRF-pinning/TUI-v2/parallel-scheduler surface below is
on `main` only and ships with the next release (v0.2.0). Every claim here
was checked against the tree, not against plan text.

> **v1.0.0 + v1.1→v2.0 status update (2026-12-21):** **`v1.0.0`** shipped
> (Bank v3 `111/111`, `10.37 s/task`, `56.3k` tok/task; CL-Bench incl.
> Docker tasks `codebase_adaptation` and `sales_prediction`; CortexDB
> beating SQLite across measured rows). `main` now also carries the
> `v1.1` → `v2.0` Pure-Rust parity stack (`open_loops`, `teams_policy`,
> `PerceptionMode`, `DataResidencyPolicy`/`AirGapPolicy`, `ActionLedger`/DLQ,
> `dlp_firewall`, `finance_math`, `version_store`, `rbac`, `task_queue`,
> `forget_topic`, `call_bridge`, `meeting_notes`, `mail_dav`, `office_writer`,
> `vector_acl`, `totp`, `control_plane_ui`, `screencast`, `openai_realtime`,
> `computer_win`, `desktop/` Tauri 2 scaffold). See
> [`V2-ARCHITECTURE.md`](V2-ARCHITECTURE.md) and
> [`../CHANGELOG.md`](../CHANGELOG.md).
>
> **Wave 3 update (2026-12-15, v0.11.0, T15 truth pass):** T11 moved the
> session/memory/schedule stores onto CortexDB (`.cdb` dirs,
> `.pre-cortexdb.bak` migration, no SQLite importer) — SQLite mentions in
> the phase notes below are superseded accordingly. T12 consolidated the
> browser surface to 8 tools with CDP Fetch SSRF interception (redirects/
> subresources re-decided; WebSocket + DNS-rebinding residuals remain).
> T13 added the proactive read-only research loop (web-process ticker,
> pre-run token reservation, run records, 30-run auto-pause). T14
> consolidated multi-agent spawning on one delegation substrate. T1D
> measured CortexDB vs SQLite (slower on 6 of 8 rows; see BENCHMARKS.md).
> Learning is opt-in since v0.10.0 (`--learning` / `PRIMECORTEX_LEARNING=1`),
> superseding the wave-6.5 opt-out note below. MSRV 1.89 upgrade landed;
> `cargo deny` is green (Phase 4).

## Phase 0 — Scaffold (done)

- [x] Workspace + 10 crates compile; fake-provider agent loop end-to-end.
- [x] Tools registry + `fs.read` (cwd-confined), guardrails, compaction.
- [x] Memory store (SQLite + FTS5; since W3/T11: CortexDB), skill lifecycle (eval-gated promotion).
- [x] ACP facade (`initialize`/`session/new`/`prompt`), eval scenarios, CLI (`repl`/`eval`/`serve`).

## Phase 1 — Real agent day-to-day (done on `main` @24e82e2, 2026-12-09)

Verified against the tree — not against the CLI strings:

- [x] `shell.run` (foreground, approval-gated, secret-env scrubbed; tool
  output secret-redacted fail-closed in the core loop; the `sh -c`
  confinement is policy/approval, not an OS sandbox),
  `fs.write`/`fs.edit`, `git.status/diff/log`. (`git.commit` is **not**
  registered here; it belongs to the parallel runtime wave and is not
  claimed before it merges.)
- [x] Provider hardening: retries/backoff with jitter, usage accounting
  (`UsageAccounting`), model listing (OpenAI-compatible `GET /models`;
  `Unsupported` where a provider cannot list), native Anthropic Messages
  and OpenAI Responses transports (plus role routing — every non-worker
  role defaults to the worker route until configured). Amazon Bedrock
  Converse transport landed in wave 6 (SigV4 by hand with `sha2`/`hmac`,
  event-stream parsing, AWS vector + fixture tests; no live AWS calls).
- [x] Session persistence (SQLite; since W3/T11: CortexDB `.cdb`): resume/fork/branch, history search
  (`sessions grep`, in-process substring scan — no FTS over sessions),
  export (md/JSONL/transcript-JSON). Memory recall is the separate
  FTS hybrid store (CortexDB since T11) and is unchanged by this.
- [x] Dirigent driver: full ACP surface on the PrimeCortex side
  (`initialize`, `session/new/load/resume`, `session/prompt` with
  `session/update` streaming, `session/cancel`, permission round-trips
  over a real stdio transport), catalog entry in Dirigent
  (system-only; launch aligned to `primecortex acp`). Host `fs/*`
  callbacks: implemented in wave 6 (advertise-gated delegation of
  `fs.read`/`fs.write`; local fallback otherwise).

## Phase 1.5 — Platform & runtime waves (done on `main`, 2026-12-09/10)

- [x] Role-based provider routing as a library
  (`primecortex-provider::routing`: planner/worker/reviewer/compactor/
  embedder → named routes on chat-completions/responses/messages/fake
  wires, ordered fallbacks, TOML round-trip). Honest limit: the binary
  does not load a routing config yet — it resolves one env endpoint
  (`PRIMECORTEX_BASE_URL`/`_API_KEY`/`_MODEL`/`_PROVIDER`/`_REASONING`).
- [x] MCP stdio client bridge as a library (`primecortex-tools`:
  TOML `[servers.<name>]` config, `mcp.<server>.<tool>` exposure; only
  `direct` registers tools today — `deferred`/`codemode`/`hidden` parse
  but are refused at registration). Honest limit: the binary does not
  load an MCP config yet. Dead-man hooks/security pipeline landed with
  the same wave.
- [x] `git.commit` (approval-gated, argv-only, branch guard, never
  pushes), ACP session persistence over the data-dir store, and
  `serve --acp` accepted next to the bare `acp` subcommand
  (Dirigent launches `primecortex acp`).
- [x] Scheduler ticker: `schedule run` fires due cron jobs as agent
  turns in the foreground (default 30 s interval, deny-by-default
  approvals, Ctrl-C stops cleanly) and persists run history
  (`last_run`/`status`/`runs`) in `schedule.json` (since W3/T11: `schedule.cdb`).
- [x] Daily-use CLI surface: `run`, `repl`/`chat`, `sessions
  list/show/resume/fork/delete/export/grep`, `models`, `doctor`,
  `memory recall/add/lessons/list`, `skills
  list/select/promote/show`, `schedule list/next/add/run`, plus
  `tui`, `acp`/`serve`, `eval`/`bench` (see README).

## Phase 1.6 — Wave-4 surfaces & hardening (done on `main` @ `60f5637`, 2026-12-10; not in the `v0.1.0` tag)

- [x] Full TUI (`0f24d84`): multiline composer (Shift+Enter, auto-resize
  ≤ 6 rows, ↑/↓ history with draft restore), slash commands
  (`/help /new /sessions /fork /delete /model /reasoning /tools /clear
  /quit`, refused while a turn runs), markdown-light rendering
  (bold/italic/code/fenced/headings), dimmed collapsible thinking rows
  (`Ctrl-T`, via a non-breaking `on_thinking_delta` observer hook),
  mouse wheel/clicks, theme tokens (basis only, no theme engine).
- [x] PTY shell sessions (`f946052`): `shell.open/write/read/kill` via
  `portable-pty` — real pseudo-terminal, owner-checked per agent
  session, `cwd`-confined, env scrubbed like `shell.run`, ring-capped
  output, group kill with reap. `open`/`write` approval-gated.
- [x] Real `browser.fetch` via CDP (`f946052`): headless local Chromium
  (`PRIMECORTEX_CHROMIUM`), navigate + rendered-text extraction, fresh
  browser per call, killed/reaped. Honest `Unsupported` without the env
  var. No screenshots/interaction at the time; in-browser redirects were
  not re-guarded then (superseded by W3/T12: CDP Fetch guard re-decides
  redirects/subresources; WebSocket + DNS-rebinding residuals remain).
- [x] Voice hooks (`f946052`): `voice.transcribe` over a locally
  configured `whisper.cpp` (`PRIMECORTEX_WHISPER_BIN`/`_MODEL`) and the
  `primecortex voice status` probe. (TTS was status-only there; wave 6
  wires real `voice.speak` over local `espeak`/`piper` binaries — see
  Phase 3.)
- [x] MCP streamable-HTTP transport (`f946052`):
  `McpTransport::Http { url, auth_header }` next to stdio (existing
  configs unchanged), real rmcp client, loopback tower+axum fixture
  round-trip test. The binary still does not load an MCP config (see
  Phase 1.5) — transport exists in the library, wiring does not.
- [x] SSRF DNS pinning (`b0c20ec`): every `web.fetch`/`web.search` hop
  resolves through a `DnsResolver` seam before connecting; any
  non-global answer poisons the hop; reqwest `resolve_to_addrs` pins
  the checked addresses (Host/SNI intact); ports 80/443 only without
  `allow_private_localhost`. Fake-resolver rebinding/mixed-answer tests.
- [x] ACP wire-id index (`b0c20ec`): `wire_id` column + secondary index
  in the session store (idempotent v1→v2 migration, legacy title-marker
  backfill); empty ACP sessions survive a restart.
- [x] Parallel scheduler (`b0c20ec`): `schedule run` fires due jobs
  concurrently, bounded by `--max-concurrent` (default 4, `0` =
  unlimited), `CatchUpPolicy` (`once` default / `skip` / `catch-up`
  burst) for missed slots, run history rotated to the newest 20 per job.
- [x] `docs/MSRV-UPGRADE.md`: exact 1.85→1.89 + rmcp 2.2→3.13 +
  rusqlite 0.32→0.41 procedure. **Superseded (done):** the upgrade landed
  (MSRV 1.89, rmcp 3.13; the product workspace no longer carries rusqlite
  at all — SQLite lives only in the excluded bench crate, rusqlite 0.44)
  and `cargo deny` is green again (see Phase 4).


> **Wave 6.5 update (2026-12-10, worktree `feat/pc6-core`, not yet on
> `main`):** the paper learning systems below are implemented and
> wired into every turn path (see `docs/LEARNING-SYSTEM.md`):
> Reflexion buffer (`reflections` table, Reviewer role, capped
> prompt injection, `primecortex reflect`), ExpeL pool + insights
> (ADD/EDIT/UPVOTE/DOWNVOTE, `memory lessons`/`memory insight`),
> ACE playbook (delta curator + grow-and-refine, `primecortex
> playbook`), Voyager composition + top-5 retrieval, generative-
> agents importance-triggered reflection (`memory reflect`), and
> MemGPT paging over the compaction service (`--page-budget`,
> `memory.page_in/out`). Opt-out at the time: `PRIMECORTEX_LEARNING=0`
> (superseded since v0.10.0: learning is opt-in — `--learning` /
> `PRIMECORTEX_LEARNING=1` / `learning = true`).
> Trigger context persists losslessly as JSON (`trigger_json`).
> All of it is fake-provider tested; no live-model numbers exist.

## Phase 2 — Learning advantage

- [x] Hybrid memory recall (FTS + graph traversal + vector ranking), contradiction decay
      (1-hop graph expansion feeds recall ranking with a `graph` score part,
      tag filter intact, default-on but bit-stable with no edges;
      contradiction decay via a documented polarity heuristic lowers the
      older entry's effective confidence at ranking time; edges manageable
      via `memory link/unlink/edges`. Vector ranking remains opt-in
      (`--vector`), not default.)
- [x] Model-assisted skill distillation; per-project skill scoping; eval suites per skill
      (`extract_candidate_model_assisted` summarises via a configured
      provider with heuristic fallback; `scope` front-matter filters
      `skills select` by cwd, globals apply everywhere; promotion gate
      ≥ 0.7 + incumbent win unchanged.)
- [~] Benchmarks vs Hermes/Prime/Claude Code/Codex/pi on shared scenarios (speed, pass rate, tokens)
      (`bench` now runs three shared scenarios — readonly repo task, tool
      loop, memory recall — deterministically against the fake provider;
      an optional external runner probes `claude`/`codex`/`pi`/`hermes`/
      `grok`/`dot` and honestly reports `not installed` when absent.
      **No foreign-harness numbers are measured** (binaries absent on the
      build host); fake-provider timings are recorded in BENCHMARKS.md.)

## Phase 3 — Surface & autonomy

- [x] Telegram gateway (`primecortex telegram`, worktree
      `feat/pc7-telegram`, not yet on `main`): real Bot API
      long-polling (`getUpdates`, offset persisted in
      `<data-dir>/telegram-offset`), **mandatory** numeric chat-id
      allowlist (`PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS` — unset/empty
      refuses to start, there is no open mode; non-allowlisted chats
      never start a turn), bot token env-only
      (`PRIMECORTEX_TELEGRAM_BOT_TOKEN`, never a flag/file/log line),
      one agent turn per allowed text via the central `build_agent`
      builders (session per chat), replies chunked to 4096 chars,
      `/start`+`/help` help text, `/new` fresh session, `@botname`
      mentions stripped, network/429/5xx backoff-retry, Ctrl-C stops
      cleanly. Honest limits: **no webhook** (long-poll only, no
      inbound port), **no inline-button flow**, plain text only (no
      media), no approval round-trip over Telegram (usual approval
      flags apply). Tested offline against a loopback
      (`127.0.0.1`) axum mock Bot API with the fake provider — no
      live Telegram/model calls exist in tests.
- [x] TUI (ratatui) inside the binary; web UI served by the same binary.
      (The ratatui TUI is full-featured since wave 4 (Phase 1.6):
      `primecortex tui` with session list, streaming transcript,
      markdown-light + thinking rows, multiline composer, slash
      commands, mouse and keyboard approvals; without a TTY it prints a
        hint and exits 0. The web UI exists since wave 6:
        `primecortex web` (axum, embedded single-file frontend) serves the
        session list from the store, SSE-streamed chat with tool cards and
        approval buttons, session create/delete, plus the
        OpenAI-compatible `/v1/models` + `/v1/chat/completions` for
        Open WebUI/LibreChat/LobeChat. Honest limits: loopback-only by
        default, optional `PRIMECORTEX_WEB_TOKEN` gate, **no HTTPS in the
        binary** — a reverse proxy with TLS belongs in front; `serve` remains
        the ACP stdio server.)
- [x] Scheduling/cron, heartbeats, goal/autonomy dialogs, subagent-steer.
      (`schedule run --heartbeat SECONDS` fires the heartbeat in the ticker;
      `primecortex goal` persists a durable goal + runs a goal-prefixed
      turn (`goal show`/`clear`); `primecortex wave "<prompt>" --agents N` runs
      `run_wave_with` with Ctrl-C cancellation and JSON outcomes, and the
      labelled `wave a=<goal> b=<goal>` form runs the spawned/message-bus
      path (bus transcript printed). Filesystem checkpoints before mutating
      dispatches + `rollback`, session-start context files (SOUL first),
      `@`-reference expansion and `/personality` presets landed in the same
      wave. Since wave 6.5 the web UI adds real subagent-steer: `@agent:`/
      `@assistant:` mentions are non-blocking handoffs with visible task
      cards (self in-process, foreign agents over real ACP stdio,
      uninstalled agents refused honestly), Personal Assistants (agent +
      options + standing instructions, persisted), a live background
      counter, a **local** `primecortex handoff` daemon continuation
      (no cloud backend), Self-Refine (`--self-refine N`, cap 8) and local
      remote control (one-time-code pairing, revocable device credentials,
      live-transcript SSE and steer over loopback/token; wave 6.6).)
- [~] Browser tool surface, voice (dictation/TTS), image tools, sandbox containers
      (`web.fetch`/`web.search` exist — SSRF-guarded static fetch with
      DNS pinning, SearXNG search via `PRIMECORTEX_WEB_SEARCH_URL` — and
      real `browser.fetch` via local headless Chromium/CDP exists since
      wave 4, honest `Unsupported` without `PRIMECORTEX_CHROMIUM`
      (since W3/T12: one CDP engine, 8-tool gated surface
      `browser.open/open_profile/snapshot/cua/screenshot/eval/close/fetch`,
      CDP Fetch SSRF guard on every in-renderer HTTP(S) request;
      WebSocket/DNS-rebinding residuals remain); the
      `voice.transcribe` whisper.cpp hook + `voice status` probe exist and
      real `voice.speak` TTS runs over a local `espeak-ng`/`espeak`/`piper`
      binary (honest `Unsupported` without one); `image.generate` runs an
      operator-configured `PRIMECORTEX_IMAGE_CMD` template and
      `vision.analyze` a configured `PRIMECORTEX_VISION_*` endpoint (both
      honest `Unsupported` otherwise). `code.exec` gained a probed built-in
      sandbox (wave 6: operator launcher → unshare namespaces → bwrap →
      rlimit fallback with `allow_net=true`; honest `Unsupported`
      otherwise, loopback-listener test). `computer.screenshot` runs the
      operator template (`PRIMECORTEX_SCREENSHOT_CMD`) or an
      auto-detected `grim` (Wayland) / `scrot` / ImageMagick `import`
      (X11); `computer.click`/`computer.type` run the real `xdotool`
      when `DISPLAY` + `xdotool` exist and otherwise honestly return
      `Unsupported` naming `xdotool`/`DISPLAY` (no fake automation).
      The web composer gained a Web-Speech-API dictation mic button
      (feature-detected; needs localhost or HTTPS); `voice.speak`
      gained `flite` as a third local TTS backend.
      `shell.run`/PTY confinement remains approval policy + cwd confinement.)

## Phase 4 — Polish & release

- [~] `cargo deny` clean, MSRV checks, release binaries (x86_64/aarch64 Linux first).
      CI + tag release workflows exist (`.github/workflows/release.yml`
      publishes `primecortex-v<version>-<target>.tar.gz` for
      x86_64/aarch64 Linux, `THIRD_PARTY_LICENSES.html` and
      `SHA256SUMS.txt`); `cargo deny` is **green** (licenses/bans/
      sources/advisories — the MSRV 1.89 upgrade moved rmcp/rusqlite
      off the pinned advisories, see the `deny.toml` RESOLVED note and
      `docs/MSRV-UPGRADE.md`; only chrono/chrono-tz *unmaintained*
      ignores remain). The `v0.1.0`
      tag (`bdbc159`, 2026-12-10) predates wave 4: the assets published
      for it (x86_64 tar.gz sha256 `3de1073b…`, aarch64 `e093f668…`,
      re-verified 2026-12-10) do **not** contain PTY/CDP/MCP-HTTP/
      SSRF-pinning/TUI-v2/parallel-scheduler — those shipped with v0.10.0
      (2026-12-15); W3 follows in v0.11.0. A `primecortex-cli` crates.io publication has **not** happened
      (`cargo install --path` from a checkout is the source route today).
- [x] Docs: provider matrix, skill format, threat model (wave 6:
      `docs/PROVIDER-MATRIX.md`, `docs/SKILL-FORMAT.md`,
      `docs/THREAT-MODEL.md` — checked against the tree, honest limits
      included). Eval methodology remains `docs/BENCHMARKS.md`.
