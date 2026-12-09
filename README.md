# PrimeCortex

**PrimeCortex** is a 100% Rust agent harness that learns. It is built to outperform
Hermes Agent, Prime Agent, Claude Code, Codex (ChatGPT) and pi across speed,
memory, tool use, and evaluated quality — and to keep its own surface in
[Dirigent](https://github.com/Marco-Lu2508/dirigent), the multi-agent workspace.

> Status: **scaffold / v0.1.0 in progress**. APIs are unstable.

## Why PrimeCortex

Every serious harness today is strong somewhere and weak somewhere else:

- **Hermes Agent** — best-in-class learning loop, skills and memory, but Python.
- **Prime Agent** — fast Rust-native driving of many agents in Dirigent.
- **Claude Code / Codex / pi** — excellent coding loops, tool surfaces and UX.
- **Dirigent** — the surface: multi-pane workbench for many agents at once.

PrimeCortex takes all of it into one Rust-native runtime:

1. **Fastest loop in Rust** — async, zero-copy where it matters, compiled binary,
   sub-10 ms cold start target, streaming-first tool execution.
2. **Best learning loop** — durable memory (hybrid FTS + graph + vectors),
   skill extraction from successful runs, eval-driven promotion of skills and
   prompts, session replay and branching. What works is kept; what fails is
   measured, not guessed.
3. **Everything the others can do** — tools, terminal/PTY, browser, editor/diff,
   git, MCP, skills, subagent delegation, scheduling/cron, sandbox + approvals,
   provider routing (OpenRouter / LutzRouter / Meta Muse / Bedrock / OpenAI /
   Anthropic / local), ACP for Dirigent, voice, observability and evals.
4. **Own surface** — CLI + TUI now; Dirigent workbench is the primary GUI.
   No Python runtime, no Electron, one static binary per platform.

## Architecture (target)

```
crates/
  primecortex-types      shared domain types (sessions, tools, memory, skills)
  primecortex-provider   Provider trait + OpenAI-compatible / Anthropic / Bedrock impls
  primecortex-tools      Tool trait + built-ins (fs, shell, git, web, browser hooks)
  primecortex-memory     SQLite store: FTS5 + knowledge graph + vectors, hybrid recall
  primecortex-skills     skill format, extraction, eval-gated promotion
  primecortex-core       Think-Act-Observe loop, compaction, guardrails, approvals
  primecortex-orchestrate subagent delegation, parallel waves, scheduling
  primecortex-acp        Agent Client Protocol driver for Dirigent
  primecortex-cli        `primecortex` binary: REPL/TUI, serve, eval, bench
  primecortex-eval       offline evals + benchmarks vs other harnesses
```

Principles: **eval-driven learning** (no skill or prompt ships without a measured
win), **boring reliability** (SQLite, typed errors, no silent failures),
**provider-neutral** (any OpenAI-compatible endpoint works out of the box),
**safe by default** (approvals for destructive actions, secret redaction,
sandbox hooks).

## Quick start (planned)

```bash
cargo install primecortex-cli   # after first release
primecortex                     # interactive REPL (model: Muse Ember 1.1 via LutzRouter/OpenRouter)
primecortex serve --acp         # ACP server for Dirigent
primecortex eval                # run offline eval suite
```

## Development

```bash
source /opt/data/projects/dirigent-env.sh   # on Marco's homelab host only
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

License: Apache-2.0. See `LICENSE`.
