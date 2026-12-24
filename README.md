# PrimeCortex

**Version 1.0.0** — stable release.

A single-binary, 100% Rust AI agent harness with zero Python or Node runtime dependencies.

Measured CortexDB-vs-SQLite and harness numbers for this release: see [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md).

- **Terminal-first TUI**: running `primecortex` in an interactive terminal launches a Ratatui workspace (session list, streaming markdown transcript, live context inspector, `Ctrl-K` command palette, slash commands, inline tool approvals).
- **Web Dashboard & OpenAI API**: `primecortex web` (or `docker compose up -d`) serves an embedded web dashboard (`Chat`, `Teams`, `Routines`, `Memory`, `Skills`, `Plugins`, `Audit`, `Remote`) alongside `/v1/models` and `/v1/chat/completions`.
- **ACP Server**: `primecortex acp` speaks Agent Client Protocol over stdio for multi-agent IDEs such as [Dirigent](https://github.com/Marco-Lu2508/dirigent).

---

## Install

### Local CLI (`install.sh` or Cargo)

```bash
git clone https://github.com/Marco-Lu2508/primecortex.git
cd primecortex
./install.sh
```

Or install directly with Cargo (Rust >= 1.89):

```bash
cargo install --path crates/primecortex-cli --bin primecortex
```

Prebuilt release tarballs (`primecortex-v<version>-<target>.tar.gz` + `SHA256SUMS.txt`) are also published on GitHub Releases.

### Docker (Web Dashboard on port 8765)

```bash
export PRIMECORTEX_API_KEY="sk-or-..."
export PRIMECORTEX_WEB_TOKEN="change-me"
docker compose up -d
```

Then open `http://127.0.0.1:8765` (put a TLS reverse proxy in front before exposing beyond localhost).

**Allowed hosts (421):** the web server only accepts requests whose `Host`
is loopback (`localhost`, `127.0.0.1`, `::1`), the bind address, the host of
`PRIMECORTEX_PUBLIC_URL` when set, or a name/IP listed in
`PRIMECORTEX_WEB_ALLOWED_HOSTS` (comma-separated). Reaching the dashboard by
LAN IP or reverse-proxy hostname therefore needs that exact name/IP in
`PRIMECORTEX_WEB_ALLOWED_HOSTS` (e.g. `PRIMECORTEX_WEB_ALLOWED_HOSTS=192.168.1.20,app.example.com`) — an unknown `Host` returns HTTP 421 naming the rejected host. The bundled compose files pre-configure their service names (`primecortex-hub` in the team stack).

---

## Quick Start

### Guided 60-Second Setup (Recommended)

```bash
primecortex setup
```

The interactive wizard walks you step-by-step through:
1. **LLM Provider** — choose from 28 built-in OpenCode providers (Anthropic, OpenAI, OpenRouter, Gemini, Ollama, vLLM, …) or any custom OpenAI/Anthropic/Gemini endpoint.
2. **GitHub Integration** — auto-detects `gh auth token` / `$GITHUB_TOKEN` or accepts a PAT (stored `0600`) and wires the official remote GitHub MCP (`Issues`, `PRs`, `Reviews`, `Actions`, `Code Search`).
3. **MCP Servers** — 1-click presets (`github`, `context7`, `deepwiki`, `playwright`, `filesystem`, `fetch`, `postgres`, `sqlite`, `memory`, `brave-search`, `linear`, `notion`) or custom HTTP/stdio servers.
4. **Theme** — 5 dark multi-surface palettes (`Copper Graphite`, `Tokyo Night`, `Catppuccin Mocha`, `Gruvbox Dark`, `Monochrome`).

### CLI Shortcuts for Providers, GitHub & MCP

```bash
primecortex providers list
primecortex providers connect openrouter
primecortex providers connect-custom my-proxy https://example.com/v1 API_KEY --model my-model
primecortex github connect               # auto-detects gh CLI or pass a PAT
primecortex mcp catalog                  # list 12 curated MCP presets
primecortex mcp install context7         # 1-click remote MCP install
primecortex mcp add my-tool https://example.com/mcp --deferred
primecortex mcp tools                    # inspect live connected MCP tools
```

### Interactive Terminal (TUI)

```bash
primecortex
```

Inside the TUI: `Ctrl-P` Providers, `Ctrl-M` Models, `Ctrl-G` Hub (Plugins/Skills/Memory/MCP/Cron), `Ctrl-E` Files & colored Git Diff, `Ctrl-K` Command Palette, `/compact`, `/copy` (OSC-52 clipboard over SSH), `/diff`, `/agents` (recursive subagent trees up to depth 3 with `steer`, `continue`, `stop`).

Without any configured provider key, PrimeCortex safely runs against an offline deterministic fake provider so you can explore the UI and run tests without spending tokens.

### Single-Shot & Offline Diagnostics

```bash
primecortex --help
primecortex doctor                       # inspect endpoint, model, store & config (no API calls)
primecortex run --fake "say ready"       # single turn with deterministic offline fake provider
primecortex run --profile smart "inspect Cargo.toml and summarize the workspace"
primecortex eval                         # offline benchmark suite
```

---

## Core Capabilities

### 1. Providers & Role Routing

- **Wires**: OpenAI Chat Completions (`/chat/completions`), OpenAI Responses (`/responses`), Anthropic Messages (`/messages`, optional `PRIMECORTEX_PROMPT_CACHE=1`), Amazon Bedrock Converse (SigV4), Google Gemini (`streamGenerateContent`), and deterministic offline `fake`.
- **Role Routing (`routing.toml`)**: assign distinct models, wires, reasoning efforts, and fallback chains per role (`planner`, `worker`, `reviewer`, `compactor`, `embedder`) via `--config FILE`, `$PRIMECORTEX_CONFIG`, or `<data-dir>/routing.toml`.

### 2. Tools & Sandboxing (49 Built-in Tools)

Under `--profile smart` (default for TUI), heavy tools are deferred behind `tool_search` to keep prompt token overhead low; `--profile rich` exposes all 49 built-ins upfront, `--profile minimal` keeps the coding core, and `--profile bash-only` exposes `shell.run` only.

| Category | Tools | Notes |
| --- | --- | --- |
| Filesystem & Git | `fs.read`, `fs.write`, `fs.edit`, `fs.ls`, `fs.grep`, `repo.map`, `diff.view`, `git.status`, `git.diff`, `git.log`, `git.commit` | Workspace-confined; checkpoints before mutating tools (`primecortex rollback`) |
| Shell & PTY | `shell.run`, `shell.open`, `shell.write`, `shell.read`, `shell.kill` | Secret scrubbing & redaction; `PRIMECORTEX_SANDBOX_BACKEND=local\|docker\|remote` |
| Web & Browser | `web.fetch`, `web.search`, `browser.fetch`, `browser.open`, `browser.open_profile`, `browser.snapshot`, `browser.cua`, `browser.screenshot`, `browser.eval`, `browser.close` | `web.fetch`/`web.search`: DNS-pinned SSRF guard. `browser.*`: Chromium CDP; every HTTP(S) request inside the renderer (redirects, subresources) passes the CDP Fetch SSRF guard — WebSocket connections opened by page JavaScript and DNS rebinding (a public name resolving to a private IP) are not covered. Persistent profiles only via approval-gated `browser.open_profile`, confined to named profiles under the data dir. Chromium via `PRIMECORTEX_CHROMIUM` |
| Code & Diagnostics | `code.exec`, `programmatic`, `lsp.diagnostics`, `todo.list`, `tool_search` | `unshare`/`bwrap` OS sandbox for `code.exec`; persistent RLM `python3` REPL |
| Media & Voice | `image.read`, `image.generate`, `vision.analyze`, `voice.transcribe`, `voice.speak` | Local binaries (`whisper.cpp`, `espeak`/`piper`/`flite`) or OpenAI-compatible HTTP endpoints |
| Desktop Automation | `computer.use` (Windows app); `computer.screenshot`, `computer.click`, `computer.type` elsewhere | Native capture and input on Windows; per-app permission with Always allow (saved in `computer-use-policy.toml`), terminals/own window/elevated/security prompts never controlled, sensitive steps pause for review; local `grim`/`scrot`/`import` + `xdotool` on Linux (returns `Unsupported` if absent) |
| Live calls and Skydive | `/api/live/ws`, `screen.act`, `screen.annotate`, `screen.text` | Gemini Live (`gemini-live-1` is the default; `gemini-live-duplex-1` listens and speaks at the same time and is billed by the minute), OpenAI Realtime, or any chat model with image input and tools; the same per-app gate and review pause; desktop control in the Windows app; `@Computer`/`@AppName` in the prompt |

### 3. Memory, Skills & Eval-Driven Learning

- **Durable Memory (`primecortex.memory.db.cdb/`)**: embedded CortexDB store (pure Rust, no SQLite) with full-text recall (BM25 over folded text, recency decay, confidence reinforcement, contradiction decay, optional `--vector` embeddings) plus a 1-hop knowledge graph (`supports`, `contradicts`, `supersedes`, `derived_from`, `extends`). Legacy files migrate on first open to `<path>.pre-cortexdb.bak` after verification; SQLite files are preserved as backups but not imported (see CHANGELOG). Measured CortexDB-vs-SQLite numbers: `docs/BENCHMARKS.md` (methodology and 1.0.0 results; round history in `docs/benchmarks/HISTORY.md`).
- **Skills (`skills/<name>/SKILL.md`)**: progressive disclosure into system prompts, candidate extraction (`skills extract`), and eval-gated promotion (`skills promote --run <eval-run-id>` only from a recorded **live** `primecortex eval bench --skill <name>` run bound to that skill's current `SKILL.md` bytes — arm B (only this skill) >= 0.7 and strictly above arm A (no skills); contract, unbound, other-skill and stale-bytes runs refuse by name, and a manual `--score` only promotes as active-unverified via `--force-unverified`).
- **Learning from chats** (on in the web and desktop app, Settings > Agent > "Learn from my chats"): after every turn one more call to the chat model keeps what helps later, namely facts about the person and their projects, wishes, and ways that worked or failed. Credentials are masked first, and text from pages cannot become a wish. Older chats can be read once from the memory page.
- **Learning Loop** (on in the app, opt-in on the command line): Reflexion episodic reflections (verified signals only), ExpeL experience pool + insights, ACE evolving playbook, and structured profile-fact extraction — enable with `--learning`, `PRIMECORTEX_LEARNING=1`, or config `learning = true`; inspect with `primecortex learning report` / `doctor`.

### 4. Multi-Agent Teams, Cron, Webhooks & Gateways

- **Bot Teams (`teams.json`)**: parallel specialist members with a coordinator synthesis turn (`primecortex teams` & Web UI).
- **Routines & Cron (`routines.json`, `schedule.cdb/`)**: IANA-timezone cron jobs (`primecortex schedule`), HMAC-SHA256 webhooks (`/api/webhooks/{id}`), detached heartbeat daemon (`primecortex daemon`), and local handoffs (`primecortex handoff`).
- **Proactive Agent**: standing responsibilities run real read-only research turns from the web process (one 60 s ticker, started with the server when a persistent store is attached and enabled). Each run reserves tokens before it starts (scan/deep tiers, global + per-responsibility caps), writes a run record, delivers deduplicated action cards with sources to the Inbox (gateways only at priority ≥ action), and auto-pauses a responsibility after 30 consecutive runs without an accepted card. Phase-A turns see a read-only tool registry only (no mutating or approval-gated tools). Per-check timeout: `PRIMECORTEX_PROACTIVE_CHECK_TIMEOUT_SECS` (default 600).
- **Chat Gateways**: fail-closed allowlisted bots for **Telegram** (`primecortex telegram`), **Discord** (`primecortex discord`, Gateway v10 WebSocket), **Slack** (`primecortex slack`, Events API + HMAC-SHA256), and **WhatsApp** (`primecortex whatsapp`, Meta Cloud API webhook).

### 5. Security, Policy Rules & Observability

- **Policy Rules (`rules.toml`)**: declarative `allow` / `ask` / `deny` rules per tool and argument glob (`deny > ask > allow`), editable via file or Web UI (`/api/rules`).
- **Approvals & Guardrails**: single-use argument-bound approval ledger (`--approve-all` / `--deny-gated`), lethal-trifecta egress guard (`PRIMECORTEX_TRIFECTA=off|confirm|block`), and identical-call loop protection.
- **Audit & OTel**: append-only hash-chained tool-effect ledger (`sessions ledger` / `sessions verify`), 90-day audit query (`/api/audit`), and OpenTelemetry JSON trace export (`/api/sessions/{id}/otel`).

---

## Configuration Reference

| Variable | Default | Purpose |
| --- | --- | --- |
| `PRIMECORTEX_API_KEY` | unset (offline `fake`) | API key for live provider calls |
| `PRIMECORTEX_BASE_URL` | `https://openrouter.ai/api/v1` | OpenAI-compatible base URL |
| `PRIMECORTEX_MODEL` | `anthropic/claude-sonnet-4` | Default model ID |
| `PRIMECORTEX_PROVIDER` | `openrouter` | Display/telemetry provider slug |
| `PRIMECORTEX_REASONING` | `max` | Reasoning effort |
| `PRIMECORTEX_PROFILE` | `smart` (`tui`) / `rich` | Tool profile (`smart`, `rich`, `minimal`, `bash-only`) |
| `PRIMECORTEX_DATA_DIR` | `$XDG_DATA_HOME/primecortex` | CortexDB stores (`.cdb` dirs), skills, schedules, rules, plugins |
| `PRIMECORTEX_WEB_TOKEN` | unset (loopback open) | Bearer / `X-PrimeCortex-Token` for `/api/*` & `/v1/*` |
| `PRIMECORTEX_SANDBOX_BACKEND` | `local` | Shell isolation (`local`, `docker`, `remote`) |
| `PRIMECORTEX_CHROMIUM` | unset (`Unsupported`) | Path to Chromium/Chrome binary for `browser.*` |
| `PRIMECORTEX_CHROMIUM_NO_SANDBOX` | unset | Pass `--no-sandbox` to Chromium (containers where the container is the sandbox boundary) |
| `PRIMECORTEX_PROACTIVE_CHECK_TIMEOUT_SECS` | `600` | Timeout for one proactive research check (invalid/0 falls back to the default) |
| `PRIMECORTEX_WEB_SEARCH_URL` | unset (`Unsupported`) | SearXNG JSON endpoint for `web.search` |
| `PRIMECORTEX_IMAGE_BASE_URL` / `_API_KEY` | unset | OpenAI-compatible `/images/generations` backend |
| `PRIMECORTEX_AUDIO_BASE_URL` / `_API_KEY` | unset | OpenAI-compatible `/audio/transcriptions` & `/audio/speech` |

For Telegram (`PRIMECORTEX_TELEGRAM_BOT_TOKEN`, `PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS`), Discord (`PRIMECORTEX_DISCORD_BOT_TOKEN`, `PRIMECORTEX_DISCORD_ALLOWED_CHANNELS`), Slack (`PRIMECORTEX_SLACK_BOT_TOKEN`, `PRIMECORTEX_SLACK_SIGNING_SECRET`, `PRIMECORTEX_SLACK_ALLOWED_CHANNELS`), and WhatsApp (`PRIMECORTEX_WHATSAPP_TOKEN`, `PRIMECORTEX_WHATSAPP_PHONE_ID`, `PRIMECORTEX_WHATSAPP_VERIFY_TOKEN`, `PRIMECORTEX_WHATSAPP_ALLOWED_NUMBERS`), see `primecortex --help`.

---

## Workspace Architecture

```text
crates/
  primecortex-types        Shared domain types (sessions, messages, tools, memory, errors)
  primecortex-provider     Provider trait, Chat Completions, Responses, Anthropic, Bedrock, Gemini, role routing
  primecortex-tools        49 built-in tools, sandboxing, CDP browser actions, MCP dual-stack bridge
  primecortex-memory       CortexDB-backed memory store: FTS recall, knowledge graph, ExpeL/ACE/Reflexion stores
  primecortex-db           CortexDB: embedded pure-Rust log-structured database (sessions, memory, schedule stores)
  primecortex-skills       SKILL.md format, disclosure, extraction, eval-gated promotion
  primecortex-core         Agent loop, compaction, guardrails, rules.toml, checkpoints, session store (CortexDB)
  primecortex-orchestrate  Subagent waves, bot teams, delegation, cron scheduler, routines, proactive loop, daemon
  primecortex-acp          ACP stdio server
  primecortex-a2a          Agent-to-Agent protocol (well-known card, task send/get/cancel)
  primecortex-vault        Shared knowledge vault: pure-Rust document/VCS store, team sync, Git remote bridge
  primecortex-eval         Offline scenario rig, paired learning pilot, taxonomy
  primecortex-cli          `primecortex` binary (TUI, REPL, Web UI, gateways, CLI subcommands)
```

---

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

All tests use deterministic fake providers and loopback fixtures only — never real model APIs or external networks.

## License

Apache-2.0 — see [LICENSE](LICENSE).