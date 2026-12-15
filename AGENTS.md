# PrimeCortex — project rules

## Identity

PrimeCortex is a 100% Rust agent harness. Its surface in the desktop/web world
is **Dirigent**; it also ships its own CLI/TUI. It must be able to do everything
Hermes Agent, Prime Agent, Claude Code, Codex and pi can do — and learn better
(eval-gated skills/memory) and run faster (compiled Rust, streaming-first).

## Rules (binding for every contributor and subagent)

- **Rust only** for the runtime. No Python sidecars, no Node processes in the
  shipped binary. Tests may use local fixtures only.
- **Edition 2024**, MSRV 1.89. No `unsafe` without a documented safety proof
  and a reviewer-approved reason.
- No `unwrap`/`expect` outside tests. Every public item documented.
  Files stay under ~300 lines; split modules early.
- **No secrets, tokens, real user data or private hostnames** in code, tests,
  fixtures, logs or commit messages.
- Tests never call real models or the real network: use fake providers,
  local `127.0.0.1` servers and synthetic fixtures only.
- **Eval-driven learning:** a skill, prompt or memory-promotion change ships
  only with a measured eval win from a recorded eval run (see
  `crates/primecortex-eval`; contract/fake-provider scenarios measure
  harness mechanics only and are labelled `contract`). Skill promotion
  (`skills promote --run`) additionally requires a **live** run
  **bound to that skill's current `SKILL.md` bytes** (name + SHA-256,
  produced by `eval bench --skill NAME`) whose arm B (only this
  skill) is at/above the promotion threshold and strictly above
  arm A (no skills); `--force-unverified` is the only bypass and
  writes `unverified: true`. "Not
  supported" is returned as `Unsupported` — never faked.
- Dependencies: check the latest version on crates.io first, pin deliberately
  with a one-line reason comment in `[workspace.dependencies]`, name it in the
  commit body.
- Conventional Commits. Author: the contributor. Never force-push `main`.
- Disk discipline on shared hosts: reuse the per-repo cargo target dir,
  remove throwaway build caches when done, never fill the host disk.

## Quality gates (must be green)

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Architecture

See `docs/ARCHITECTURE.md` and `docs/ROADMAP.md`. Provider default in tests
is a deterministic offline fake; live runs support any of the 28 built-in
providers or custom OpenAI/Anthropic/Gemini-compatible endpoints via
`primecortex setup`.
