# PrimeCortex

**PrimeCortex** is a 100% Rust agent harness: one compiled binary with a
persistent CLI/TUI, a SQLite-backed session/memory store, built-in tools, and
an ACP (Agent Client Protocol) stdio server so it runs inside
[Dirigent](https://github.com/Marco-Lu2508/dirigent), the multi-agent
workspace. Muse Ember 1.1 via any OpenAI-compatible endpoint is the
built-in live default; without an API key it runs on a deterministic fake
provider, fully offline.

> Status: **v0.1.0 tagged** (2026-12-10). APIs are unstable. See
> `docs/ROADMAP.md` for what is done and what is deliberately still open —
> this README claims nothing the tree does not contain.

## Install

### Release binary (Linux x86_64 / aarch64, from a release tag)

Each release tag publishes
`primecortex-v<version>-<target>.tar.gz` assets (for v0.1.0:
`primecortex-v0.1.0-x86_64-unknown-linux-gnu.tar.gz` and the
`aarch64-unknown-linux-gnu` counterpart), `THIRD_PARTY_LICENSES.html` and
`SHA256SUMS.txt`. The tarball contains a folder
`primecortex-v<version>-<target>/` with `primecortex`,
`primecortex-mcp-fake` (a test fixture binary) and `LICENSE`.

```bash
VERSION=v0.1.0
TARGET=x86_64-unknown-linux-gnu
curl -fsSLO "https://github.com/Marco-Lu2508/primecortex/releases/download/$VERSION/primecortex-$VERSION-$TARGET.tar.gz"
curl -fsSLO "https://github.com/Marco-Lu2508/primecortex/releases/download/$VERSION/SHA256SUMS.txt"
sha256sum -c SHA256SUMS.txt   # verify before extracting
tar -xzf "primecortex-$VERSION-$TARGET.tar.gz"
install -m 0755 "primecortex-$VERSION-$TARGET/primecortex" ~/.local/bin/primecortex
primecortex doctor
```

### From source (Cargo)

PrimeCortex is not published to crates.io yet. Install the binary from a
checkout:

```bash
git clone https://github.com/Marco-Lu2508/primecortex
cd primecortex
cargo install --path crates/primecortex-cli   # installs ~/.cargo/bin/primecortex
# or build in place:
cargo build --release -p primecortex-cli --bin primecortex
```

Dirigent users: add the binary to `PATH` (or `~/.local/bin` /
`~/.cargo/bin`, which Dirigent probes) and Dirigent launches
`primecortex acp`. Dirigent ≥ the v0.1.0 wiring also offers a managed
binary install from the same release assets (see "Dirigent" below).

## Quick start

Offline, no key, no network (deterministic fake provider):

```bash
primecortex --help
primecortex doctor                       # offline config check, no model calls
primecortex run --fake "say ready"       # prints the fake reply, usage, session id
primecortex repl                         # interactive line REPL (fake without a key)
primecortex eval                         # offline scenario suite (fake, exit 1 if mean < 0.5)
primecortex sessions list
```

Live mode needs an OpenAI-compatible endpoint key:

```bash
export PRIMECORTEX_API_KEY=...                       # required for live turns
export PRIMECORTEX_BASE_URL=https://openrouter.ai/api/v1   # default; e.g. a LutzRouter URL
export PRIMECORTEX_MODEL=meta/muse-ember-1.1               # default
primecortex run "summarize the changes in this repo"
primecortex models                             # GET /models on the configured endpoint
```

Without `PRIMECORTEX_API_KEY` every agent command silently uses the fake
provider (`fake-model`, reply `ready` for the default text script) — that is
deliberate: tests and probes must never spend a real model call by accident.
`--fake` forces the fake even when a key is present.

## Commands

`primecortex` with no arguments starts the REPL. Unknown commands exit 2;
`--help` / `-h` / `help` print the usage text. Shared flags (where listed):
`--cwd DIR`, `--model M`, `--reasoning E`, `--data-dir DIR`, `--fake`,
`--approve-all` / `--deny-gated` (mutually exclusive).

| Command | What it does |
| --- | --- |
| `run "<prompt>"` | One turn, prints reply + tools run + usage + `session: <id>`, persists the session. |
| `repl` / `chat [<session-id>]` | Line REPL; optional id resumes that session. Empty line or Ctrl-C exits. |
| `tui [<session-id>]` | ratatui TUI: session list, streaming transcript, composer, keyboard approvals. Needs a TTY on stdin **and** stdout; without one it prints a hint and exits 0. |
| `acp` | ACP stdio server (newline-delimited JSON-RPC; stdout is the wire, logs go to stderr). |
| `serve [--acp]` | Same ACP server; Dirigent launches `primecortex acp`, `serve --acp` is accepted too. |
| `sessions list` | List persisted sessions (id, updated, provider, model, title). |
| `sessions show <id>` | Session metadata + transcript by index. |
| `sessions resume <id>` | Alias for `repl <id>`. |
| `sessions fork <id> [--at N]` | Fork at message `N` (default: whole transcript). |
| `sessions delete <id>` | Delete a persisted session. |
| `sessions export <id> [--format md\|jsonl\|transcript-json]` | Render transcript (default `md`). |
| `sessions grep "<query>"` | Case-insensitive substring search over all transcripts (in-process scan, no FTS over sessions). |
| `models [--provider …] [--model M]` | List models of the configured endpoint (`GET /models`); `--fake` prints the offline note. |
| `doctor [--online] [--data-dir DIR]` | Offline config report: endpoint, model, reasoning, key set?, data-dir writability, store presence. Never makes a model call. |
| `memory recall "<query>" [--limit N]` | Hybrid-ranked recall with scores (default limit 10). |
| `memory add [--kind fact\|preference\|lesson\|procedure] "<text>"` | Store one entry (default kind `fact`). |
| `memory lessons` / `memory list` | Lesson-kind entries / recent entries (default limit 20, max 100). |
| `skills list` | Installed skills with status (`active`/`candidate`/`archived`). |
| `skills select "<prompt>"` | Active skills matching the prompt, with scores. |
| `skills show <name>` | Print the skill document. |
| `skills promote <name> --score E` | Promote to active only if `E` clears the gate (≥ 0.7 and beats any incumbent) — refused without a score. |
| `schedule list` / `schedule next` | Persisted cron jobs with next run; the next upcoming run overall. |
| `schedule add "<label>" "<cron>" "<zone>" "<prompt>"` | Add a job (IANA zone, e.g. `Europe/Berlin`). |
| `schedule run [--interval SECONDS]` | Foreground ticker (default 30 s): fires due jobs as agent turns, persists run history in `schedule.json`, Ctrl-C stops cleanly. Deny-by-default approvals unless `--approve-all`. |
| `eval` / `bench` | Run the built-in offline scenarios (`Scenario::builtin()`, currently the `text-turn` scenario) against the fake provider; exit 1 if the mean score is < 0.5. |

Approval policy: gated tools (`shell.run`, `git.commit`) need approval.
`--approve-all` allows them, `--deny-gated` refuses them, otherwise a TTY
prompts (`y`/`yes` only) and non-TTY stdin denies silently — headless-safe.

### Data directory

Sessions, memory, skills and schedule live under one data dir, resolved as
`--data-dir` > `$PRIMECORTEX_DATA_DIR` > `$XDG_DATA_HOME/primecortex` >
`./primecortex-data`:

```text
primecortex.chat.db      SQLite sessions
primecortex.memory.db    SQLite memory (FTS5 + graph edges)
skills/<name>/SKILL.md   one document per skill
schedule.json            cron jobs + run history (last_run/status/runs)
```

## Tools

All registered by `builtin_registry()` (13 tools). Paths are confined to the
workspace cwd; `shell.run` additionally scrubs secret-looking environment
variables and redacts secrets in output.

| Tool | Approval | Notes |
| --- | --- | --- |
| `fs.read` | — | UTF-8 text file inside the workspace. |
| `fs.write` | — | Create/replace a workspace file atomically, parents as needed. |
| `fs.edit` | — | Replace exactly one occurrence of `old_string`; fails on 0 or >1 hits. |
| `fs.ls` | — | Recursive listing (hidden included, `.git` skipped). |
| `fs.grep` | — | Recursive text search; `.gitignore`-aware coarsely, binary files skipped, `literal: true` for substrings. |
| `shell.run` | **yes** | Foreground `sh -c` in a confined subdir, timeout default 30 s (max 600), output truncated (30 000 chars/stream). **No PTY and no OS sandbox**: the shell can still reference absolute paths — containment is approval policy, not kernel confinement. |
| `git.status` / `git.diff` / `git.log` | — | Via the `git` CLI, argv-only (no shell). |
| `git.commit` | **yes** | Stages listed `paths` (mutually exclusive with `all: true` → `git commit -a`), or commits what is already staged. Optional `expected_branch` guard; refuses detached HEAD; **never pushes**; reports branch + new sha. |
| `web.fetch` | — | HTTP(S) GET → text (HTML reduced to text). SSRF-guarded: private/loopback/link-local refused unless `allow_private_localhost`. Redirects default 5 (max 20), body default 1 MiB (max 16 MiB), timeout default 20 s (max 120). |
| `web.search` | — | SearXNG-compatible endpoint from `$PRIMECORTEX_WEB_SEARCH_URL` (`?format=json&q=…`). Without a configured endpoint it returns an honest `Unsupported` — never fabricated results. |
| `browser.fetch` | — | Real headless-Chromium rendering (CDP) when the local binary is named by `PRIMECORTEX_CHROMIUM` (no download, nothing bundled). Without that env var it returns an honest `Unsupported` naming it — never a static fetch in disguise; use `web.fetch` for static pages. |
| `image.read` | — | Local image inspection: format/media type, pixel dimensions (header parse), byte size, capped base64 preview (default 64 KiB, max 1 MiB; 0 = none). The file stays local — no upload, no OCR/vision model. Non-images rejected by magic bytes; 16 MiB file cap. |
| `diff.view` | — | Per-file read-only review diff (`path`, optional `staged`/`ref`) with additions/deletions counts; same argv-only `git diff` plumbing as `git.diff`. |
| `code.exec` | **yes** | Snippet execution (python/sh/node) **only** through an operator-configured sandbox launcher named by `PRIMECORTEX_CODE_SANDBOX` (temp workdir, scrubbed env, timeout, output caps; isolation itself is the launcher's job). Without it: honest `Unsupported`, runs nothing — never faked unsandboxed. |

### MCP

`primecortex-tools` ships an MCP stdio client (rmcp) with a TOML config
(`[servers.<name>]` tables: `command`, `args`, `env`, `exposure`, per-tool
overrides). Tools of a server expose as `mcp.<server>.<tool>`. Only
`exposure = "direct"` registers tools today; `deferred`, `codemode` and
`hidden` parse and validate but are refused honestly at registration time.
The release tarball includes `primecortex-mcp-fake`, a fixture MCP server
used by the client tests.

Honest wiring state: the `primecortex` binary loads
`<data-dir>/mcp.toml` in `run`/`repl`/`tui`/`acp`/`schedule run`
(missing file = no MCP tools, no error; invalid file = hard error;
a server that fails to connect is reported and skipped).
`primecortex mcp tools` connects the configured servers, prints
their tools, and exits; `primecortex mcp serve` exposes
PrimeCortex's own tools as an MCP server over stdio (approval-gated
tools are refused there — MCP has no approval round-trip).

## Providers and routing

The binary resolves one live endpoint from the environment (table below) and
speaks the OpenAI-compatible chat-completions wire with streaming SSE,
retries with backoff/jitter, and usage accounting. `primecortex models`
uses `GET /models` where the provider supports it.

| Env var | Default |
| --- | --- |
| `PRIMECORTEX_BASE_URL` | `https://openrouter.ai/api/v1` |
| `PRIMECORTEX_API_KEY` | unset → fake provider (offline) |
| `PRIMECORTEX_MODEL` | `meta/muse-ember-1.1` |
| `PRIMECORTEX_PROVIDER` | `openrouter` (display slug; e.g. `lutzrouter`) |
| `PRIMECORTEX_REASONING` | `max` |
| `PRIMECORTEX_DATA_DIR` | see "Data directory" above |
| `PRIMECORTEX_WEB_SEARCH_URL` | unset → `web.search` returns `Unsupported` |

`--model` / `--reasoning` override per invocation. Keys are read from the
environment only and never logged.

Role routing exists as a library (`primecortex-provider::routing`): roles
`planner` / `worker` / `reviewer` / `compactor` / `embedder` map to named
provider routes (wires: `chat_completions`, `responses`, `messages`,
`fake`) with ordered fallbacks, parsed from TOML. Unconfigured roles resolve
to the worker route (Muse Ember 1.1, reasoning `max`). Native Anthropic
Messages and OpenAI Responses provider implementations also exist in the
crate. Honest wiring state: the binary does not yet load a routing config —
it uses the single env-resolved endpoint above. There is no Bedrock
transport.

## Dirigent (ACP)

`primecortex acp` speaks ACP v1 over stdio: `initialize`, `session/new`,
`session/load`, `session/resume`, `session/prompt` with streamed
`session/update` notifications, `session/cancel`, and
`session/request_permission` for gated tools (`allow_once` / `reject_once`).
Sessions opened through the CLI are durable (SQLite); load/resume replay
history after a restart. Host `fs/*` callbacks are **not** implemented —
tools run locally in the session workspace. Details:
`docs/dirigent-integration.md`.

## Memory, skills, scheduling — honest state

- **Memory**: SQLite/FTS5 hybrid recall (text relevance + recency decay +
  stored confidence + tag overlap), dedup on normalized text + kind, and a
  knowledge-graph edge store (`supports`, `contradicts`, `supersedes`, …)
  queryable from the crate. **No vector/embeddings ranking and no
  contradiction decay** yet; graph edges are not exposed in the CLI.
- **Skills**: `<name>/SKILL.md` documents with a candidate → active
  lifecycle. Promotion requires an eval score ≥ 0.7 that beats the
  incumbent (`skills promote --score`). Extraction from transcripts is a
  heuristic (`extract_candidate`), **not** model-assisted distillation yet.
- **Scheduling**: persisted cron registry (IANA zones) plus the foreground
  `schedule run` ticker that fires due jobs as agent turns and records
  history. `Heartbeat` exists as library data/math only — no heartbeat
  ticker fires it, and the CLI has no heartbeat command.
- **Subagents**: parallel wave execution (`run_wave`) exists in
  `primecortex-orchestrate` as a library; the CLI has no wave command yet.

## What does not exist (yet)

No invented features: no vector memory, no OS sandbox for `shell.run`
(policy/approval confinement only, no PTY), no real browser automation
(`browser.fetch` is `Unsupported`), no voice dictation/TTS, no web UI served
by the binary (`serve` is the ACP stdio server), no Bedrock transport, no
model-assisted skill distillation, no cross-harness benchmark results.
Benchmarks are logged honestly in `docs/BENCHMARKS.md` (the one measured
value today: debug-build median cold start 9 ms over 5 runs on a shared
host, 2026-12-09 — no release-profile number yet).

## Architecture

```text
crates/
  primecortex-types       shared domain types (sessions, tools, memory, skills)
  primecortex-provider    Provider trait; OpenAI-compatible, Responses, Anthropic Messages, fake; retries; role routing
  primecortex-tools       Tool trait + built-ins (fs, shell, git, web, browser placeholder) + MCP stdio client bridge
  primecortex-memory      SQLite store: FTS5 hybrid recall + knowledge-graph edges
  primecortex-skills      SKILL.md format, heuristic extraction, eval-gated promotion
  primecortex-core        Think-Act-Observe loop, compaction, guardrails, approvals, session store
  primecortex-orchestrate subagent waves (library), cron registry + heartbeats (library data)
  primecortex-acp         ACP stdio server for Dirigent
  primecortex-eval        offline eval scenarios, promotion/rank evals, perf measurement helpers
  primecortex-cli         `primecortex` binary: run/repl/tui/acp/serve + sessions/models/doctor/memory/skills/schedule/eval/bench
```

Principles: **eval-driven learning** (no skill ships without a measured
win), **boring reliability** (SQLite, typed errors, no silent failures),
**provider-neutral** (any OpenAI-compatible endpoint works out of the box),
**safe by default** (approvals for gated tools, secret redaction, deny on
non-TTY).

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On Marco's homelab host, source the Dirigent build env first
(`source /opt/data/projects/dirigent-env.sh`). Tests never call real models
or the real network: fake provider and loopback fixtures only. Note:
`cargo deny check` advisories are currently known-red (MSRV-pinned
rmcp/rusqlite — see the OPEN note in `deny.toml`); that is documented, not
hidden.

License: Apache-2.0. See `LICENSE`. Docs: `docs/ARCHITECTURE.md`,
`docs/ROADMAP.md`, `docs/BENCHMARKS.md`, `docs/dirigent-integration.md`.
