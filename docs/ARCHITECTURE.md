# PrimeCortex architecture

PrimeCortex is a 100% Rust agent harness. Dirigent is its primary surface;
the CLI/TUI (`primecortex` binary) is the secondary surface. The ACP driver
(`primecortex-acp`) makes PrimeCortex a first-class agent row inside Dirigent.

## Layers

| Crate | Responsibility |
| --- | --- |
| `primecortex-types` | Contracts only: sessions, messages, tools, memory, skills, errors. No I/O. |
| `primecortex-provider` | `Provider` trait (streaming), OpenAI-compatible client, deterministic fake. |
| `primecortex-tools` | `Tool` trait + registry + built-ins (`fs.*`, later `shell.run`, `git.*`, `web.*`, browser hooks). |
| `primecortex-memory` | SQLite store: FTS5 recall now; knowledge graph + vectors next. Local-first, one file. |
| `primecortex-skills` | Candidate extraction from runs; eval-gated promotion to Active. |
| `primecortex-core` | Think-Act-Observe loop, compaction, guardrails (steps/repeats/approvals). |
| `primecortex-orchestrate` | Parallel child waves (subagents), later scheduling. |
| `primecortex-acp` | ACP facade for Dirigent (initialize/session/prompt + events). |
| `primecortex-eval` | Deterministic scenarios + scoring; feeds skill promotion. |
| `primecortex-cli` | `primecortex` binary: `repl`, `eval`/`bench`, `serve`/`acp`. |

## Data flow (one turn)

1. User text appended to session history.
2. Core asks the provider to stream (system + history + tool definitions,
   `reasoning_effort` passed through; default `max`).
3. Text/thinking deltas accumulate; complete tool calls are collected.
4. Guardrails decide per call: allow / needs-approval (human callback) / deny.
5. Approved tools run; results are appended as `Tool` messages.
6. Repeat until the model stops or the step budget ends. Compaction shrinks
   long histories before the next turn.

## Learning loop (the differentiator)

- Successful sessions are distilled into candidate skills and memory lessons.
- Candidates are scored by `primecortex-eval` scenarios.
- Promotion requires score ≥ 0.7 and a win over the incumbent skill.
- Memory entries gain confidence on reuse (`reinforce`) and are recalled by
  FTS today, hybrid rank tomorrow. Nothing unmeasured ships.

## Provider default

Live: any OpenAI-compatible endpoint (OpenRouter, OpenAI, vLLM, Ollama,
LiteLLM, custom routers; default `anthropic/claude-sonnet-4`), native Anthropic
Messages, OpenAI Responses, Amazon Bedrock Converse, or Google Gemini with
reasoning `max` and streaming SSE. Tests: fake provider only — no network, no keys.

## Performance targets

- Cold start < 10 ms to first prompt; streaming TTFT dominated by provider.
- One static binary per platform; no Python/Node runtime.
- Token efficiency: compaction + memory recall instead of resent history.

## Security

- Tools confined to the session cwd (`fs.*` rejects escapes today).
- Destructive/gated tools require approval callbacks; deny-by-default when
  no approver is attached.
- Secrets only via env vars, never logged, redacted in tool outputs (later waves).

See `docs/ROADMAP.md` for phase order.
