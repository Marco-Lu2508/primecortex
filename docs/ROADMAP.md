# PrimeCortex roadmap

Principle: every wave ends green (`fmt`, `clippy -D warnings`, `cargo test`)
and demonstrable from the CLI. Builders run as parallel subagent waves;
the lead integrates.

## Phase 0 — Scaffold (this commit)

- [x] Workspace + 10 crates compile; fake-provider agent loop end-to-end.
- [x] Tools registry + `fs.read` (cwd-confined), guardrails, compaction.
- [x] Memory store (SQLite + FTS5), skill lifecycle (eval-gated promotion).
- [x] ACP facade (`initialize`/`session/new`/`prompt`), eval scenarios, CLI (`repl`/`eval`/`serve`).

## Phase 1 — Real agent day-to-day

- [ ] `shell.run` (PTY-backed, approval-gated, secret-redacted), `fs.write`/`fs.edit`, `git.status/diff/commit`.
- [ ] Provider hardening: retries/backoff, usage accounting, model listing, Bedrock/Anthropic native transports.
- [ ] Session persistence (SQLite): resume/fork/branch, history search, export (HTML/JSONL).
- [ ] Dirigent driver: full ACP surface (cancel, permission round-trips, fs callbacks), catalog entry.

## Phase 2 — Learning advantage

- [ ] Hybrid memory recall (FTS + graph traversal + vector ranking), contradiction decay.
- [ ] Model-assisted skill distillation; per-project skill scoping; eval suites per skill.
- [ ] Benchmarks vs Hermes/Prime/Claude Code/Codex/pi on shared scenarios (speed, pass rate, tokens).

## Phase 3 — Surface & autonomy

- [ ] TUI (ratatui) inside the binary; web UI served by the same binary.
- [ ] Scheduling/cron, heartbeats, goal/autonomy dialogs, subagent-steer.
- [ ] Browser tool surface, voice (dictation/TTS hooks), sandbox containers.

## Phase 4 — Polish & release

- [ ] `cargo deny` clean, MSRV checks, release binaries (x86_64/aarch64 Linux first).
- [ ] Docs: provider matrix, skill format, eval methodology, threat model.
