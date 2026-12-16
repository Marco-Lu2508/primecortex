# PrimeCortex architecture

PrimeCortex is a 100% Rust agent harness. Dirigent is its primary surface;
the CLI/TUI (`primecortex` binary) is the secondary surface. The ACP driver
(`primecortex-acp`) makes PrimeCortex a first-class agent row inside Dirigent.

## Layers

| Crate | Responsibility |
| --- | --- |
| `primecortex-types` | Contracts only: sessions, messages, tools, memory, skills, errors. No I/O. |
| `primecortex-provider` | `Provider` trait (streaming), OpenAI-compatible client, deterministic fake. |
| `primecortex-tools` | `Tool` trait + registry + built-ins (`fs.*`, `shell.*`, `git.*`, `web.*`, browser CDP surface, media/code-mode). |
| `primecortex-memory` | CortexDB store (`<path>.cdb/`): folding-FTS + index recall candidates, `rank.rs` scoring, knowledge graph. Migrates legacy files to `<path>.pre-cortexdb.bak` after verification; no SQLite importer. |
| `primecortex-db` | CortexDB: embedded pure-Rust log-structured database (multi-process commits, snapshots/hints, FTS, vectors). Backs the session, memory and schedule stores. |
| `primecortex-skills` | Candidate extraction from runs; eval-gated promotion to Active. |
| `primecortex-core` | Think-Act-Observe loop, compaction, guardrails (steps/repeats/approvals), CortexDB session store. |
| `primecortex-orchestrate` | Delegation substrate (`spawn_child_turn`), waves, teams, delegation hub, cron/schedule, routines, proactive read-only loop, daemon. |
| `primecortex-acp` | ACP facade for Dirigent (initialize/session/prompt + events), optional `SessionStore` attach for load/resume. |
| `primecortex-a2a` | Agent-to-Agent protocol: well-known agent card, `tasks/send`/`get`/`cancel`, discovery/call tools. |
| `primecortex-vault` | Shared knowledge vault: pure-Rust document DB + content-addressed VCS, authenticated team sync, optional Git remote bridge. |
| `primecortex-eval` | Deterministic scenarios + scoring; feeds skill promotion. |
| `primecortex-cli` | `primecortex` binary: TUI, web dashboard, `acp`, gateways, CLI subcommands. |

## Data flow (one turn)

1. User text appended to session history.
2. Core asks the provider to stream (system + history + tool definitions,
   `reasoning_effort` passed through; default `max`).
3. Text/thinking deltas accumulate; complete tool calls are collected.
4. Guardrails decide per call: allow / needs-approval (human callback) / deny.
5. Approved tools run; results are appended as `Tool` messages.
6. Repeat until the model stops or the step budget ends. Compaction shrinks
   long histories before the next turn.
7. At a clean final acceptance in a workspace-changing turn, an
   independent fresh-context critic (task + diffs + executed
   commands only, never the agent's prose) may review the change;
   on `issues` the findings are injected and the agent gets one
   more round (see `docs/CONFIG.md` §Independent review).

## Learning loop (the differentiator)

- Successful sessions are distilled into candidate skills and memory lessons.
- Candidates are scored by `primecortex-eval` scenarios.
- Promotion requires score ≥ 0.7 and a win over the incumbent skill.
- Memory entries gain confidence on reuse (`reinforce`) and are recalled by
  CortexDB FTS + index candidates (tag/entity/relation/recent) under the
  unchanged `rank.rs` scoring (graph score part included). Nothing unmeasured ships.

## Provider default

Live: any OpenAI-compatible endpoint (OpenRouter, OpenAI, vLLM, Ollama,
LiteLLM, custom routers; default `anthropic/claude-sonnet-4`), native Anthropic
Messages, OpenAI Responses, Amazon Bedrock Converse, or Google Gemini with
reasoning `max` and streaming SSE. Tests: fake provider only — no network, no keys.

## Performance targets

- Cold start: 7 ms median (release build, 2026-12-10, median of 5 via
  `measure_cold_start_median` on `primecortex repl` with EOF stdin; shared
  host under load — see `docs/BENCHMARKS.md`). Budget < 100 ms CLI. Streaming
  TTFT is dominated by the provider.
- One static binary per platform; no Python/Node runtime.
- Token efficiency: compaction + memory recall instead of resent history.

## Security

- Tools confined to the session cwd (`fs.*` rejects escapes today).
- Destructive/gated tools require approval callbacks; deny-by-default when
  no approver is attached.
- Secrets only via env vars, never logged, redacted in tool outputs (later waves).

See `docs/ROADMAP.md` for phase order.
