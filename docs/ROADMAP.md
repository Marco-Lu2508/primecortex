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

## Phase 0 — Scaffold (done)

- [x] Workspace + 10 crates compile; fake-provider agent loop end-to-end.
- [x] Tools registry + `fs.read` (cwd-confined), guardrails, compaction.
- [x] Memory store (SQLite + FTS5), skill lifecycle (eval-gated promotion).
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
  role defaults to the worker route until configured). **Bedrock native
  transport: still open** — no Bedrock code exists in the tree.
- [x] Session persistence (SQLite): resume/fork/branch, history search
  (`sessions grep`, in-process substring scan — no FTS over sessions),
  export (md/JSONL/transcript-JSON). Memory recall is the separate
  FTS5 hybrid store and is unchanged by this.
- [x] Dirigent driver: full ACP surface on the PrimeCortex side
  (`initialize`, `session/new/load/resume`, `session/prompt` with
  `session/update` streaming, `session/cancel`, permission round-trips
  over a real stdio transport), catalog entry in Dirigent
  (system-only; launch aligned to `primecortex acp`). Host `fs/*`
  callbacks: **not implemented** — tools run locally in the workspace.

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
  (`last_run`/`status`/`runs`) in `schedule.json`.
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
  var. No screenshots/interaction; in-browser redirects are not
  re-guarded (documented residual risk).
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
  rusqlite 0.32→0.41 procedure. No pins changed yet — `cargo deny`
  advisories stay honestly red until the upgrade lands.

## Phase 2 — Learning advantage

- [ ] Hybrid memory recall (FTS + graph traversal + vector ranking), contradiction decay
      (FTS5 + recency + confidence + tag-overlap ranking exists, plus a
      knowledge-graph edge store queryable from the crate; **vectors and
      contradiction decay do not exist**, and graph edges are not exposed
      in the CLI or fed into recall ranking.)
- [ ] Model-assisted skill distillation; per-project skill scoping; eval suites per skill
      (heuristic transcript extraction + eval-gated promotion ≥ 0.7 exist;
      model-assisted distillation and per-project scoping do not.)
- [ ] Benchmarks vs Hermes/Prime/Claude Code/Codex/pi on shared scenarios (speed, pass rate, tokens)
      (offline `eval`/`bench` harness exists — currently one built-in
      `text-turn` scenario against the fake provider; **no cross-harness
      numbers are measured**, see `docs/BENCHMARKS.md`.)

## Phase 3 — Surface & autonomy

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
- [~] Scheduling/cron, heartbeats, goal/autonomy dialogs, subagent-steer.
      (Persisted cron registry + `next_run_after` exist and the
      foreground `schedule run` ticker fires due jobs as agent turns —
      in parallel, bounded, with catch-up policy since wave 4.
      `Heartbeat` is library data/math only — nothing fires it. Goal/
      autonomy dialogs from the CLI do not exist. Since wave 6.5 the
      web UI has real subagent-steer: `@agent:`/`@assistant:` mentions
      are non-blocking handoffs with visible task cards (self
      in-process, foreign agents over real ACP stdio, uninstalled
      agents refused honestly), Personal Assistants (agent + options
      + standing instructions, persisted), a live background counter,
      and a **local** `primecortex handoff` daemon continuation
      (`send`/`list`/`get` — no cloud backend). Self-Refine
      (`--self-refine N`, Hermes FEEDBACK→REFINE at the same model,
      cap 8, stop marker in feedback) landed in the core the same
      wave. Remote control (wave 6.6, local variant): one-time-code
      pairing, revocable device credentials, live-transcript SSE and
      steer messages over loopback/token — no cloud relay, no
      discovery; `computer.screenshot` runs only via a configured
      `PRIMECORTEX_SCREENSHOT_CMD`, `computer.click`/`computer.type`
      are always honest `Unsupported` (no GUI backend, no fake
      automation).)
- [~] Browser tool surface, voice (dictation/TTS), image tools, sandbox containers
      (`web.fetch`/`web.search` exist — SSRF-guarded static fetch with
      DNS pinning, SearXNG search via `PRIMECORTEX_WEB_SEARCH_URL` — and
      real `browser.fetch` via local headless Chromium/CDP exists since
      wave 4, honest `Unsupported` without `PRIMECORTEX_CHROMIUM`; since
      wave 6 the `voice.transcribe` whisper.cpp hook is joined by real
      `voice.speak` TTS over a local `espeak-ng`/`espeak`/`piper` binary
      (honest `Unsupported` without one, `voice status` shows the found
      backend), `image.generate` runs an operator-configured
      `PRIMECORTEX_IMAGE_CMD` template (honest `Unsupported` otherwise),
      and `vision.analyze` asks a configured `PRIMECORTEX_VISION_*`
      endpoint (honest `Unsupported` otherwise; `image.read` stays the
      local no-upload inspector). There is no OS sandbox in the tree;
      `shell.run`/PTY confinement is approval policy + cwd confinement.)

## Phase 4 — Polish & release

- [~] `cargo deny` clean, MSRV checks, release binaries (x86_64/aarch64 Linux first).
      CI + tag release workflows exist (`.github/workflows/release.yml`
      publishes `primecortex-v<version>-<target>.tar.gz` for
      x86_64/aarch64 Linux, `THIRD_PARTY_LICENSES.html` and
      `SHA256SUMS.txt`); `cargo deny` licenses/bans/sources are clean but
      advisories are **known red** (rmcp 2.2.0 / rusqlite 0.32 MSRV pins
      — see `deny.toml` OPEN note and `docs/MSRV-UPGRADE.md`). The `v0.1.0`
      tag (`bdbc159`, 2026-12-10) predates wave 4: the assets published
      for it (x86_64 tar.gz sha256 `3de1073b…`, aarch64 `e093f668…`,
      re-verified 2026-12-10) do **not** contain PTY/CDP/MCP-HTTP/
      SSRF-pinning/TUI-v2/parallel-scheduler — those ship with v0.2.0,
      a `primecortex-cli` crates.io publication has **not** happened
      (`cargo install --path` from a checkout is the source route today).
- [ ] Docs: provider matrix, skill format, eval methodology, threat model.
      (Architecture, benchmarks and Dirigent integration docs exist;
      provider matrix / skill format / threat model do not.)
