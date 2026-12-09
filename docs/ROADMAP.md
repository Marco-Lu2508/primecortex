# PrimeCortex roadmap

Principle: every wave ends green (`fmt`, `clippy -D warnings`, `cargo test`)
and demonstrable from the CLI. Builders run as parallel subagent waves;
the lead integrates.

Stand for the Phase 2/3 sections below: `main` @ `bdbc159` (2026-12-10),
i.e. after the platform, runtime, TUI, web and release waves. Every claim
here was checked against the tree, not against plan text.

## Phase 0 — Scaffold (done)

- [x] Workspace + 10 crates compile; fake-provider agent loop end-to-end.
- [x] Tools registry + `fs.read` (cwd-confined), guardrails, compaction.
- [x] Memory store (SQLite + FTS5), skill lifecycle (eval-gated promotion).
- [x] ACP facade (`initialize`/`session/new`/`prompt`), eval scenarios, CLI (`repl`/`eval`/`serve`).

## Phase 1 — Real agent day-to-day (done on `main` @24e82e2, 2026-12-09)

Verified against the tree — not against the CLI strings:

- [x] `shell.run` (foreground, approval-gated, secret-env scrubbed; tool
  output secret-redacted fail-closed in the core loop; **no PTY** — the
  `sh -c` confinement is policy/approval, not an OS sandbox),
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

- [~] TUI (ratatui) inside the binary; web UI served by the same binary.
      (The ratatui TUI exists: `primecortex tui` with session list,
      streaming transcript, composer and keyboard approvals; without a
      TTY it prints a hint and exits 0. A web UI does **not** exist —
      `serve` is the ACP stdio server, not an HTTP UI.)
- [~] Scheduling/cron, heartbeats, goal/autonomy dialogs, subagent-steer.
      (Persisted cron registry + `next_run_after` exist and the
      foreground `schedule run` ticker fires due jobs as agent turns.
      `Heartbeat` is library data/math only — nothing fires it. Goal/
      autonomy dialogs and subagent-steer from the CLI do not exist;
      parallel waves exist as the `run_wave` library only.)
- [ ] Browser tool surface, voice (dictation/TTS hooks), sandbox containers
      (`web.fetch`/`web.search` exist — SSRF-guarded static fetch,
      SearXNG search via `PRIMECORTEX_WEB_SEARCH_URL` — but **real
      browser automation does not**: `browser.fetch` is registered and
      always returns `Unsupported`. There is no voice code and no OS
      sandbox in the tree; `shell.run` confinement is approval policy.)

## Phase 4 — Polish & release

- [~] `cargo deny` clean, MSRV checks, release binaries (x86_64/aarch64 Linux first).
      CI + tag release workflows exist (`.github/workflows/release.yml`
      publishes `primecortex-v<version>-<target>.tar.gz` for
      x86_64/aarch64 Linux, `THIRD_PARTY_LICENSES.html` and
      `SHA256SUMS.txt`); `cargo deny` licenses/bans/sources are clean but
      advisories are **known red** (rmcp 2.2.0 / rusqlite 0.32 MSRV pins
      — see `deny.toml` OPEN note). The `v0.1.0` tag was cut on
      2026-12-10 (`bdbc159`); a `primecortex-cli` crates.io publication
      has **not** happened (`cargo install --path` from a checkout is the
      source route today).
- [ ] Docs: provider matrix, skill format, eval methodology, threat model.
      (Architecture, benchmarks and Dirigent integration docs exist;
      provider matrix / skill format / threat model do not.)
