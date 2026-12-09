# PrimeCortex roadmap

Principle: every wave ends green (`fmt`, `clippy -D warnings`, `cargo test`)
and demonstrable from the CLI. Builders run as parallel subagent waves;
the lead integrates.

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

## Phase 2 — Learning advantage

- [ ] Hybrid memory recall (FTS + graph traversal + vector ranking), contradiction decay
      (FTS5 + recency + confidence hybrid ranking exists; vectors/contradiction decay do not)
- [ ] Model-assisted skill distillation; per-project skill scoping; eval suites per skill
- [ ] Benchmarks vs Hermes/Prime/Claude Code/Codex/pi on shared scenarios (speed, pass rate, tokens)

## Phase 3 — Surface & autonomy

- [ ] TUI (ratatui) inside the binary; web UI served by the same binary.
      (A REPL with session/memory/skills/schedule commands exists; the
      ratatui TUI and the web UI do not.)
- [ ] Scheduling/cron, heartbeats, goal/autonomy dialogs, subagent-steer.
      (Persisted cron registry + `next_run_after` exist and are listed by
      the CLI; no ticker fires jobs in this build.)
- [ ] Browser tool surface, voice (dictation/TTS hooks), sandbox containers

## Phase 4 — Polish & release

- [~] `cargo deny` clean, MSRV checks, release binaries (x86_64/aarch64 Linux first).
      CI + tag release workflows exist (`.github/workflows/`, see below);
      `cargo deny` licenses/bans/sources are clean but advisories are
      **known red** (rmcp 2.2.0 / rusqlite 0.32 MSRV pins — see `deny.toml`
      OPEN note). A first `v0.1.0` tag has not been cut.
- [ ] Docs: provider matrix, skill format, eval methodology, threat model.
      (Architecture, benchmarks and Dirigent integration docs exist;
      provider matrix / skill format / threat model do not.)
