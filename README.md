# PrimeCortex

**PrimeCortex** is a 100% Rust agent harness: one compiled binary with a
persistent CLI/TUI, a SQLite-backed session/memory store, built-in tools, and
an ACP (Agent Client Protocol) stdio server so it runs inside
[Dirigent](https://github.com/Marco-Lu2508/dirigent), the multi-agent
workspace. Muse Ember 1.1 via any OpenAI-compatible endpoint is the
built-in live default; without an API key it runs on a deterministic fake
provider, fully offline.

> Status: **v0.7.0 tagged** (2026-12-11, tag `v0.7.0` on commit
> `ef12d59`). That tree already contains the wave-4–6.5
> surface described below: append-only tool-effect ledger
> (`sessions ledger` / `sessions verify`), harness profiles
> (Rich/Minimal/BashOnly toolsets), the identical-call loop guard,
> MCP 2026-07-28 dual-stack (stateless `server/discover` with
> legacy-session fallback) with deferred tools behind
> `tool_search`, the Gemini wire (`wire = "gemini"`,
> fixture-tested, no live verification yet), and Windows
> (x86_64 MSVC) release assets alongside Linux x86_64/aarch64.
> APIs are unstable. See `docs/ROADMAP.md`; this README claims
> nothing the tree at `v0.7.0` does not contain.


## Learning systems (wave 6.5)

The turn paths (`run`/`repl`/`tui`/`acp`/`schedule`/`wave`/`goal`)
attach a learning layer by default — opt out with
`PRIMECORTEX_LEARNING=0`:

- **Reflexion buffer**: after each non-cancelled turn, the Reviewer
  (routing role `reviewer`, same path as the worker) writes a verbal
  reflection into the `reflections` table; the newest reflections are
  injected into the next turns' system prompt (capped). Trigger
  context (outcome/importance sum/window) persists losslessly as
  JSON; provider failure falls back to an honest `[heuristic
  reflection]` template.
- **ExpeL**: experience pool (success/failure pairs) + insights
  (ADD/EDIT/UPVOTE/DOWNVOTE, count starts 2, deleted at 0) as
  `kind=insight` memories, shown by `memory lessons`. Every
  non-cancelled turn is pooled automatically (deterministic
  summary, no provider call); a success+failure pair for one task
  persists one deduped insight.
- **ACE playbook**: structured bullets
  (`heading/bullet/helpful/harmful`) with Generator/Reflector/Curator
  separation; the Curator merges a deterministic delta and grow-and-
  refine prunes duplicates and `harmful>=2` bullets. Rendered into
  the system prompt when non-empty; the curator also runs
  automatically post-turn when the playbook needs refinement, and
  manually via `playbook curate`.
- **Voyager skills**: SKILL.md `composition: a, b` injects all
  active base skills; at turn start the top-3 matching active
  skills are injected into the system prompt (progressive
  disclosure: name+description for all, full text only for a
  strong top-1, hard 6000-char cap; keyword ranking by default,
  cosine blend when vectors are supplied). The 0.7 eval
  gate applies to compositions too. `skills extract <name>`
  distills one inactive candidate from a transcript — promotion
  stays eval-gated.
- **MemGPT paging**: `--page-budget N` /
  `$PRIMECORTEX_PAGE_BUDGET` enables explicit, reversible
  `memory.page_in`/`page_out` over the compaction service
  (compaction signatures unchanged). `eval` stays bit-stable unless
  a budget is set explicitly.
- **Profile facts**: nudge-gated after non-cancelled turns the
  Reviewer also extracts explicitly stated, durable user/infra facts
  and preferences (no secrets, no guesses) into the memory store as
  tagged `fact`/`preference` entries — structured extraction
  (`response_format` JSON schema on wires that support it,
  `reasoning_effort: low`) with model-supplied `entities[]` (any
  script; heuristic fallback only when the model returns none) and
  `supersedes` by exact existing-fact ID (validated; unknown IDs
  ignored, heuristic contradiction detection remains the fallback).
  Off with `PRIMECORTEX_LEARNING=0`, a no-op in fake mode.

Detail, limits and the heuristic-vs-model split:
[`docs/LEARNING-SYSTEM.md`](docs/LEARNING-SYSTEM.md).

## Install

### Release binary (Linux x86_64 / aarch64 and Windows x86_64, from a release tag)

Each release tag publishes
`primecortex-v<version>-<target>.tar.gz` assets (for v0.7.0:
`primecortex-v0.7.0-x86_64-unknown-linux-gnu.tar.gz`, the
`aarch64-unknown-linux-gnu` counterpart, and
`primecortex-v0.7.0-x86_64-pc-windows-msvc.tar.gz` with `.exe`
binaries), `THIRD_PARTY_LICENSES.html` and
`SHA256SUMS.txt`. The tarball contains a folder
`primecortex-v<version>-<target>/` with `primecortex`
(`primecortex.exe` on Windows),
`primecortex-mcp-fake` (a test fixture binary) and `LICENSE`.

```bash
VERSION=v0.7.0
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
`primecortex acp`. Dirigent also offers a managed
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
| `run "<prompt>"` | One turn, prints reply + tools run + usage + `session: <id>`, persists the session. `--self-refine N` (0..=8, env `PRIMECORTEX_SELF_REFINE`) runs Hermes-style FEEDBACK→REFINE rounds at the same model after a clean finish. |
| `repl` / `chat [<session-id>]` | Line REPL; optional id resumes that session. Empty line or Ctrl-C exits. |
| `tui [<session-id>]` | ratatui TUI: session list, streaming transcript (markdown-light, dimmed collapsible thinking rows), auto-resizing multiline composer (Shift+Enter), slash commands (`/help /new /sessions /fork /delete /model /reasoning /tools /clear /quit`), mouse wheel/clicks, keyboard approvals. Needs a TTY on stdin **and** stdout; without one it prints a hint and exits 0. |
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
| `memory lessons` | Lessons + ExpeL insights (with importance count). |
| `memory insight add\|edit\|upvote\|downvote <id>` | ExpeL insight operators (count starts 2, deleted at 0). |
| `memory reflect [--force]` | Generative-agents reflection when the importance sum crosses the threshold (or forced). |
| `reflect list [--session ID]\|show <n>` | Episodic reflection buffer (Reflexion). |
| `playbook list\|show <id>\|prune\|curate` | ACE evolving playbook (heading/bullet/helpful/harmful); `curate` runs the curator cycle over fresh lessons and prints kept/added/merged/pruned. |
| `memory add [--kind fact\|preference\|lesson\|procedure] "<text>"` | Store one entry (default kind `fact`). |
| `memory lessons` / `memory list` | Lesson-kind entries / recent entries (default limit 20, max 100). |
| `skills list` | Installed skills with status (`active`/`candidate`/`archived`). |
| `skills select "<prompt>"` | Active skills matching the prompt, with scores. |
| `skills show <name>` | Print the skill document. |
| `skills promote <name> --score E` | Promote to active only if `E` clears the gate (≥ 0.7 and beats any incumbent) — refused without a score. |
| `skills extract <name> [--text TEXT\|--file PATH]` | Distill one INACTIVE candidate skill from a transcript (`--text`, `--file`, or stdin; role-tagged lines). Promotion stays eval-gated via `skills promote`. |
| `voice status` | Offline STT/TTS configuration probe (`PRIMECORTEX_WHISPER_BIN`/`_MODEL`, TTS backend detection for `espeak-ng`/`espeak`/`piper`/`flite` incl. found paths): prints what is set and present. Never calls a model. |
| `voice speak "<text>" [--out PATH]` | Real TTS: synthesizes `text` to a WAV (default `speak.wav`, cwd-confined) via a local `espeak-ng`/`espeak`, `piper`, or `flite` binary; honest `Unsupported` (exit 1) without one. No network. |
| `web [--port N] [--host ADDR] [--data-dir DIR] [--fake] [--self-refine N] [--delegation-depth N]` | HTTP server from the same binary: embedded web UI (session list, streaming chat, tool cards, approval buttons, `@`-mention picker, Personal Assistants, background counter, remote-control panel), `/api/sessions…` JSON API, delegation task cards and the OpenAI-compatible `/v1/models` + `/v1/chat/completions` (streaming SSE). Loopback-only by default; `PRIMECORTEX_WEB_TOKEN` gates `/api`+`/v1`. Plain HTTP — TLS belongs to a reverse proxy in front. Ctrl-C stops. |
| `telegram [--data-dir DIR] [--cwd DIR] [--model M] [--fake] [--approve-all\|--deny-gated]` | Telegram bot gateway by **long-polling** `getUpdates` (no webhook, no inbound port, no inline buttons/media — plain text only): each text from an allowlisted chat runs as one agent turn through the same builders as `run`/`repl` (session per chat in the data-dir store), the reply goes back via `sendMessage` chunked to Telegram's 4096-char limit. `/start`/`/help` answer with help text, `/new` starts a fresh session for that chat; `@botname` mentions in groups are stripped. The offset persists in `<data-dir>/telegram-offset` after every update. **Allowlist is mandatory**: without `PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS` (comma-separated numeric chat ids) the command refuses to start (exit ≠ 0) — there is no open mode; other chats get at most a short `not authorized` and never start a turn. The bot token comes **only** from `PRIMECORTEX_TELEGRAM_BOT_TOKEN` (never a flag, file or log line); `PRIMECORTEX_TELEGRAM_API_BASE` overrides the API base (default `https://api.telegram.org`; loopback mock in tests). Network/429/5xx errors back off and retry; Ctrl-C stops cleanly. Gated tools follow the usual approval flags (headless deny by default) — there is no approval round-trip over Telegram. |
| `handoff send -m "<text>" [--session ID]` / `handoff list` / `handoff get <id>` | **Local** handoff (no cloud backend): queues a record in `handoffs.json` and spawns a detached daemon on this machine that continues it when the terminal closes; daemon heartbeat + results land back in the data-dir files that `list`/`get` read. |
| `schedule list` / `schedule next` | Persisted cron jobs with next run; the next upcoming run overall. |
| `schedule add "<label>" "<cron>" "<zone>" "<prompt>"` | Add a job (IANA zone, e.g. `Europe/Berlin`). |
| `schedule run [--interval SECONDS] [--max-concurrent N] [--catch-up skip\|once\|catch-up]` | Foreground ticker (default 30 s): fires due jobs as agent turns **in parallel** (bounded, default 4 concurrent; `0` = unlimited), catch-up policy for slots missed while down (default: fire once for the stretch), persists run history in `schedule.json` (newest 20 runs per job), Ctrl-C stops cleanly. Deny-by-default approvals unless `--approve-all`. |
| `eval` / `bench` | Run the built-in offline scenarios (`Scenario::builtin()`, currently the `text-turn` scenario) against the fake provider; exit 1 if the mean score is < 0.5. |

Approval policy: gated tools (`shell.run`, `shell.open`, `shell.write`,
`git.commit`) need approval.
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
telegram-offset          `primecortex telegram` getUpdates offset (one integer; absent = fresh poll)
```

## Tools

All registered by `builtin_registry()` (29 tools, counted from its
definitions). Paths are confined to the
workspace cwd; `shell.run` and the PTY shell additionally scrub
secret-looking environment variables and redact secrets in output.
Harness profiles (`AgentConfig::profile`) filter the offered set:
`Rich` = all built-ins, `Minimal` = coding core, `BashOnly` =
`shell.run` only. The loop guard watches identical (tool,
arguments) calls per turn: it nudges from the 3rd identical call
(call not dispatched) and aborts the turn at the 5th.

| Tool | Approval | Notes |
| --- | --- | --- |
| `fs.read` | — | UTF-8 text file inside the workspace. |
| `fs.write` | — | Create/replace a workspace file atomically, parents as needed. |
| `fs.edit` | — | Replace exactly one occurrence of `old_string`; fails on 0 or >1 hits. |
| `fs.ls` | — | Recursive listing (hidden included, `.git` skipped). |
| `fs.grep` | — | Recursive text search; `.gitignore`-aware coarsely, binary files skipped, `literal: true` for substrings. |
| `shell.run` | **yes** | Foreground `sh -c` in a confined subdir, timeout default 30 s (max 600), output truncated (30 000 chars/stream). **No OS sandbox**: the shell can still reference absolute paths — containment is approval policy, not kernel confinement. |
| `shell.open` / `shell.write` | **yes** | Interactive PTY sessions (`portable-pty`): a login-ish `/bin/sh` on a real pseudo-terminal, so prompts, line editing and `cd`/`pwd` state behave like a terminal. Sessions are keyed to the owning agent session, `cwd` confined, env scrubbed like `shell.run`, output ring-capped (200 000 chars). |
| `shell.read` / `shell.kill` | — | Drain buffered PTY output (consuming) / kill the session's process group (SIGTERM, then SIGKILL after a grace period, reaped — no zombies). Reading/killing your own session is not gated. |
| `git.status` / `git.diff` / `git.log` | — | Via the `git` CLI, argv-only (no shell). |
| `git.commit` | **yes** | Stages listed `paths` (mutually exclusive with `all: true` → `git commit -a`), or commits what is already staged. Optional `expected_branch` guard; refuses detached HEAD; **never pushes**; reports branch + new sha. |
| `web.fetch` | — | HTTP(S) GET → text (HTML reduced to text). SSRF-guarded **with DNS pinning**: each hop's hostname is resolved before connecting, every resolved address must be global (one private address poisons the answer), and the connection is forced onto a checked address (`resolve_to_addrs`, Host/SNI intact) — no check-vs-connect rebinding race. Private/loopback/link-local refused unless `allow_private_localhost` (tests only); only ports 80/443 without the flag. Redirects default 5 (max 20), body default 1 MiB (max 16 MiB), timeout default 20 s (max 120). |
| `web.search` | — | SearXNG-compatible endpoint from `$PRIMECORTEX_WEB_SEARCH_URL` (`?format=json&q=…`), fetched through the same SSRF/DNS-pinning path. Without a configured endpoint it returns an honest `Unsupported` — never fabricated results. |
| `browser.fetch` | — | Real JS rendering when `PRIMECORTEX_CHROMIUM` names a locally installed Chromium/Chrome binary: spawns it headless, drives it over CDP (loopback WebSocket), navigates and extracts rendered text + title; the browser is killed and reaped after every call (one page per call, no screenshots/interaction). Without the env var (or a missing binary) it returns an honest `Unsupported` naming the var — never a static fetch in disguise. The SSRF guard applies to the start URL; redirects inside the browser are the renderer's, not re-guarded (documented residual risk). |
| `tool_search` | — | Searches deferred MCP tools (definitions held back until activated) by name/description keyword and activates the hits for this session, returning their full schemas; until activated, a deferred tool is only a name-level placeholder that refuses to run. `codemode`/`hidden` MCP tools stay skipped. |
| `voice.transcribe` | — | Runs a locally configured `whisper.cpp` (`PRIMECORTEX_WHISPER_BIN` + `PRIMECORTEX_WHISPER_MODEL`, timeout default capped at 120 s) when both files exist; otherwise honest `Unsupported` naming what is missing. `primecortex voice status` probes the configuration incl. the real TTS backend detection. |
| `voice.speak` | — | Real local TTS: `espeak-ng`/`espeak` in `PATH` first (explicit `PRIMECORTEX_TTS_ESPEAK_BIN` wins), then `piper` in `PATH` (explicit `PRIMECORTEX_TTS_PIPER_BIN` + required `PRIMECORTEX_TTS_PIPER_MODEL`), then `flite` in `PATH` (explicit `PRIMECORTEX_TTS_FLITE_BIN` wins, `flite -t TEXT -o out.wav`); `PRIMECORTEX_TTS_VOICE` is the espeak voice label. Writes a WAV to the caller-given cwd-confined `output_path` (timeout default 60 s/max 300, output capped, WAV magic + 32 MiB verified). Without a backend binary on the machine it honestly returns `Unsupported` naming what was looked for — no network, no fabricated audio. Also as `primecortex voice speak "<text>" [--out PATH]`. |
| `image.generate` | **yes** | Image generation **only** through an operator-configured command template (`PRIMECORTEX_IMAGE_CMD`, shell-free argv; `{prompt}`/`{output}` placeholders, prompt appended when none exists): the binary writes PNG/WebP/JPEG into the workspace cwd (timeout/output caps, magic bytes + 32 MiB verified). Without it: honest `Unsupported`, creates nothing — never a fabricated image. |
| `vision.analyze` | — | Asks a configured OpenAI-compatible vision endpoint (`PRIMECORTEX_VISION_BASE_URL` + `_API_KEY` + `_MODEL`) about a local image (base64 data URL, chat-completions shape; magic bytes required, 16 MiB cap). Without a configured endpoint it honestly returns `Unsupported` and uploads nothing — use `image.read` for local header inspection instead. |
| `computer.screenshot` | **yes** | Real screenshot through a local tool: operator-configured `PRIMECORTEX_SCREENSHOT_CMD` first (shell-free argv template with `{output}`), otherwise auto-detected — `grim` under Wayland (`WAYLAND_DISPLAY` set), `scrot` under X11 (`DISPLAY` set), ImageMagick `import` under X11 (PNG verified by magic bytes, 32 MiB cap). Without any backend: honest `Unsupported` naming what is missing (env var, display, tool) — captures nothing. |
| `computer.click` / `computer.type` | **yes** | Real GUI input through the local `xdotool` binary when `DISPLAY` is set and `xdotool` is in `PATH` (click: `xdotool mousemove X Y click BUTTON`, default button 1; type: `xdotool type --clearmodifiers -- TEXT`, 10000-char cap). Without that backend: honest `Unsupported` naming `xdotool`/`DISPLAY` — never a faked click/typing. Honest boundary: a real click/type drives the operator's actual desktop (focus window, possibly destructive buttons) — hence approval-gated; `mutates` stays `false` only in the sense that no workspace files change. |
| `image.read` | — | Local image inspection: format/media type, pixel dimensions (header parse), byte size, capped base64 preview (default 64 KiB, max 1 MiB; 0 = none). The file stays local — no upload, no OCR/vision model. Non-images rejected by magic bytes; 16 MiB file cap. |
| `diff.view` | — | Per-file read-only review diff (`path`, optional `staged`/`ref`) with additions/deletions counts; same argv-only `git diff` plumbing as `git.diff`. |
| `code.exec` | **yes** | Snippet execution (python/sh/node) inside a **real probed OS sandbox**: operator launcher (`PRIMECORTEX_CODE_SANDBOX`), built-in Linux `unshare` namespaces (probed; EPERM hosts skip it honestly), built-in `bwrap` when present, or — only with `allow_net=true` — an rlimit fallback (CPU/file/process caps, temp CWD, scrubbed env; labelled `isolation: rlimit_fallback`). `allow_net=false` (default) requires a network-isolating backend; with none available: honest `Unsupported`, runs nothing — never faked. Approval-gated, timeout + output caps always apply. Residual risks: `docs/THREAT-MODEL.md`. |
| `programmatic` | **yes** | RLM-style persistent `python3` REPL: variables survive across calls in the same agent session, with `rlm.spawn` and JSON-lines harness CRUD (audited as `rlm:programmatic`). Approval-gated and `mutates`, but **no OS sandbox** — it runs as the operator UID with a scrubbed env + temp CWD (stated in its own definition). Without a local `python3`: honest `Unsupported`, runs nothing. |

### MCP

`primecortex-tools` ships an MCP client (rmcp) over **stdio and streamable
HTTP** with a TOML config (`[servers.<name>]` tables: either `command`/`args`/`env`
(stdio) or a `[servers.<name>.transport]` table with `kind = "http"`, `url` and
an optional bearer `auth_header`, plus `exposure` and per-tool overrides).
The client is dual-stack: it speaks the stateless MCP 2026-07-28
lifecycle (`server/discover`, per-request `_meta`, no session id)
and the legacy session lifecycle (2025-06-18 `initialize` handshake);
`mode = "auto"` (default) probes stateless first and falls back to
the session lifecycle when the server cannot answer discover.
Tools of a server expose as `mcp.<server>.<tool>`.
`exposure = "direct"` registers tools verbatim; `deferred` registers
gated proxies whose full definitions are held back until the
built-in `tool_search` activates them for the session (calls before
activation are refused); `codemode` and `hidden` register nothing.
The release tarball includes `primecortex-mcp-fake`, a fixture MCP server
used by the client tests; the HTTP transport is tested against a real
loopback streamable-HTTP fixture server.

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
| `PRIMECORTEX_CHROMIUM` | unset → `browser.fetch` returns `Unsupported` (no browser is downloaded or bundled) |
| `PRIMECORTEX_WHISPER_BIN` / `PRIMECORTEX_WHISPER_MODEL` | unset → `voice.transcribe` returns `Unsupported`; `voice status` reports what is missing |
| `PRIMECORTEX_TTS_ESPEAK_BIN` / `PRIMECORTEX_TTS_PIPER_BIN` / `PRIMECORTEX_TTS_PIPER_MODEL` / `PRIMECORTEX_TTS_FLITE_BIN` / `PRIMECORTEX_TTS_VOICE` | unset → `PATH` lookup for `espeak-ng`/`espeak`/`piper`/`flite`; no binary found → `voice.speak` honestly `Unsupported` |
| `PRIMECORTEX_IMAGE_CMD` | unset → `image.generate` returns `Unsupported` (command template with `{prompt}`/`{output}`) |
| `PRIMECORTEX_VISION_BASE_URL` / `PRIMECORTEX_VISION_API_KEY` / `PRIMECORTEX_VISION_MODEL` | unset → `vision.analyze` returns `Unsupported` |
| `PRIMECORTEX_WEB_TOKEN` | unset → `primecortex web` API open on its bind address (loopback by default, warning printed); set → Bearer/`X-PrimeCortex-Token` required for `/api`+`/v1` |
| `PRIMECORTEX_TELEGRAM_BOT_TOKEN` | unset → `primecortex telegram` refuses to start (token is env-only: never a flag, file or log line) |
| `PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS` | unset/empty/unparseable → `primecortex telegram` refuses to start (exit ≠ 0; no open mode); comma-separated numeric chat ids, e.g. `123456789`. Messages from other chats never start a turn |
| `PRIMECORTEX_TELEGRAM_API_BASE` | default `https://api.telegram.org`; override (e.g. a loopback mock in tests) with any base URL — trailing `/` trimmed |

`--model` / `--reasoning` override per invocation. Keys are read from the
environment only and never logged.

Role routing is loaded by the binary: `--config FILE` >
`$PRIMECORTEX_CONFIG` > `<data-dir>/routing.toml` (when present) resolve
roles `planner` / `worker` / `reviewer` / `compactor` / `embedder` through
`primecortex-provider::routing` — wires `chat_completions`, `responses`,
`messages`, `bedrock`, `gemini`, `fake` with ordered fallbacks, parsed from TOML.
Env overrides (`PRIMECORTEX_MODEL`/`_BASE_URL`/`_PROVIDER`/`_REASONING`)
layer onto the worker route; `--fake` forces the deterministic fake
unless a config is named (then the config decides). A named-but-broken
config (missing file, unknown wire/provider) is a loud error — never a
silent fake. Unconfigured roles resolve to the worker route (Muse Ember
1.1, reasoning `max`). Native Anthropic Messages, OpenAI Responses,
Amazon Bedrock Converse (SigV4-signed, `wire = "bedrock"`, credentials
from `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`/`AWS_SESSION_TOKEN` +
region from `AWS_REGION` or the route's `region`) and Google Gemini
(`wire = "gemini"`, `streamGenerateContent` SSE, `x-goog-api-key`)
implementations exist
in the crate; the Bedrock transport is tested against synthetic
event-stream fixtures and the official AWS SigV4 vectors only (no live
AWS calls in tests), and the Gemini transport is fixture-tested only
(no live verification yet; it does not send `response_format` or a
thinking budget). Full matrix: `docs/PROVIDER-MATRIX.md` (updated to
the same stand: the Bedrock wire exists in routing but has no live-AWS
verification).

## Web UI + OpenAI-compatible API

`primecortex web [--port N] [--host ADDR] [--data-dir DIR] [--fake]`
(default `127.0.0.1:8765`) serves from the same binary — no separate
frontend build, no npm:

- **Web UI** at `/`: session list from the SQLite store, chat view with
  SSE streaming, tool cards, approval buttons for gated tools
  (`shell.run` etc. park the turn until you answer), session
  create/delete. `/health` is the unauthenticated probe.
- **JSON API**: `GET/POST /api/sessions`, `GET/DELETE /api/sessions/:id`,
  `POST /api/sessions/:id/chat` (SSE: `text_delta`, `tool_started`,
  `tool_finished`, `approval_requested`, `self_refine_feedback`,
  `delegation_updated`, `remote_steer`, `done`, `error`),
  `POST /api/sessions/:id/approve`.
- **@-mentions + delegation** (Codeg-parity): typing `@` in the composer
  opens a picker with Agents / Assistants / Files / Sessions / Commits.
  `@agent:<id>` / `@assistant:<name>` are **non-blocking handoffs** —
  the task card appears in the timeline immediately (handle returned,
  result collected later via `delegation_updated` SSE frames or
  `GET /api/delegations/{id}` polling). Self (`primecortex`) delegates
  in-process; foreign agents over real ACP stdio; uninstalled agents
  are refused honestly (`422`, "not installed") — never silently
  rerouted. Depth is capped (`--delegation-depth` / env, 1..=8, default 1).
- **Personal Assistants**: reusable entries (name + target agent +
  default options + standing instructions, persisted in
  `assistants.json`) creatable in the UI (`POST /api/assistants`) and
  mentionable as `@assistant:<name>`; delegation prepends their
  standing instructions.
- **Background counter**: the sidebar shows running delegations +
  in-flight turns (`GET /api/background`).
- **Remote control (local variant, no cloud)**: the primary browser
  starts a one-time pairing (`POST /api/remote/pair/start` shows a
  6-digit code); a second device/tab completes pairing
  (`/pair/complete`) and receives a long-lived credential shown
  **once** (hidden in `GET /api/remote/devices`, revocable with
  `DELETE /api/remote/devices/{id}`). Devices watch the live
  transcript over SSE (`GET /api/sessions/{id}/remote-stream`:
  history replay, then live events) and steer the session
  (`POST /api/sessions/{id}/steer`, queued as a system note into the
  next turn and broadcast live). A valid device credential passes
  the token gate; revoked/unknown credentials get `401`. Everything
  is loopback/token — there is no cloud relay and no discovery.
- **Local handoff**: `primecortex handoff send -m "…"` queues work for
  a detached daemon **on this machine** (see Commands) — honestly
  not a cloud backend.
- **Self-Refine**: `--self-refine N` (also `PRIMECORTEX_SELF_REFINE`,
  on `run`/`repl`/`web`) lets the same model review its answer and
  refine it up to N rounds (cap 8); the loop stops when the feedback
  contains "no further changes needed". Feedback rounds stream as
  `self_refine_feedback` SSE events and stay in the transcript.
- **OpenAI-compatible**: `GET /v1/models` and
  `POST /v1/chat/completions` (both `stream: true` SSE with
  `data: [DONE]` and plain JSON) — so Open WebUI / LibreChat /
  LobeChat can point at `http://127.0.0.1:8765/v1`. The `/v1` surface
  is stateless per request and persists nothing; OpenAI clients
  cannot answer tool approvals (gated tools park the turn — answer
  them in the web UI, or the turn waits).

Honest limits: **no HTTPS in the binary** (plain HTTP only — put a
reverse proxy with TLS in front for anything beyond loopback),
loopback-only by default (a non-loopback `--host` warns loudly), and
without `PRIMECORTEX_WEB_TOKEN` the API is open to whoever can reach
the bind address — the token gates `/api`+`/v1` with `Authorization:
Bearer …` or `X-PrimeCortex-Token` when set.

## Dirigent (ACP)

`primecortex acp` speaks ACP v1 over stdio: `initialize`, `session/new`,
`session/load`, `session/resume`, `session/prompt` with streamed
`session/update` notifications, `session/cancel`, and
`session/request_permission` for gated tools (`allow_once` / `reject_once`).
Sessions opened through the CLI are durable (SQLite); load/resume replay
history after a restart. Host filesystem callbacks are implemented as a
sibling of the permission round-trip: when the host advertises
`clientCapabilities.fs.readTextFile` / `writeTextFile` at `initialize`,
`fs.read`/`fs.write` delegate to `fs/read_text_file` /
`fs/write_text_file` on the host; otherwise tools run locally in the
session workspace exactly as before (`fs.edit` always stays local — the
two-call round-trip cannot guarantee read-modify-write atomicity).
Dirigent does not advertise these capabilities yet, so the local path
is the live default there. Details:
`docs/dirigent-integration.md`.

## Memory, skills, scheduling — honest state

- **Memory**: SQLite/FTS5 hybrid recall (text relevance + recency decay +
  stored confidence + tag overlap), dedup on normalized text + kind, and a
  knowledge-graph edge store (`supports`, `contradicts`, `supersedes`, …).
  Recall now expands 1-hop neighbours (edge weight × seed relevance as a
  `graph` score part, tag filter still applies) and applies
  contradiction decay: a newer entry with opposite polarity (negating
  verb heuristic over shared tokens — honestly a heuristic, EN+DE basics)
  lowers the older entry's effective confidence at ranking time (stored
  rows untouched). With no edges/contradictions the ranking is bit-stable.
  Edges are manageable from the CLI (`memory link/unlink/edges`).
  **No vector/embeddings ranking in the default path** (`--vector` opt-in
  exists). Mutating tool dispatches also land in an append-only
  tool-effect ledger (a `pending` row with a deterministic effect key
  before dispatch — the dispatch is fail-closed if that write fails —
  finalized afterwards with a result hash; `PRIMECORTEX_EFFECT_LEDGER=0`
  opts out, and without an attached session store there is nowhere to
  log). Inspect/verify it per session with `sessions ledger <id>` and
  `sessions verify <id>` (hash-chain check; leftover `pending` rows are
  flagged).
- **Skills**: `<name>/SKILL.md` documents with a candidate → active
  lifecycle. Promotion requires an eval score ≥ 0.7 that beats the
  incumbent (`skills promote --score`). Extraction from transcripts is a
  heuristic (`extract_candidate`) with an optional model-assisted stage
  (`extract_candidate_model_assisted`: a configured provider summarises
  the transcript into the draft, heuristic fallback on empty/failure).
  Skills carry an optional `scope` front-matter field (project directory
  or `*` = global); `skills select` filters by the current cwd, global
  skills apply everywhere.
- **Scheduling**: persisted cron registry (IANA zones) plus the foreground
  `schedule run` ticker: due jobs fire as agent turns **in parallel**
  (bounded by `--max-concurrent`, default 4), slots missed while the
  ticker was down follow the `--catch-up` policy (`once` by default), and
  the newest 20 runs per job persist (`last_run`/`status`/`runs`).
  The ticker now also fires a heartbeat when due:
  `schedule run --heartbeat SECONDS` wakes every SECONDS with a review
  prompt (first tick immediately; wake turns are not recorded as jobs).
  `primecortex daemon start|status|stop|attach` keeps heartbeats firing
  in a detached process (PID file + log follow, no systemd); heartbeat
  definitions live in `<data-dir>/daemon-heartbeats.json`.
- **Subagents**: parallel waves run from the CLI as
  `primecortex wave "<prompt>" --agents N` (structured JSON outcomes;
  Ctrl-C cancels the wave token) and, in spawned-harness form,
  `primecortex wave a=<goal> b=<goal>`; children are steerable mid-flight
  through the in-process message bus (`primecortex-orchestrate::messaging`,
  turn-boundary delivery) and the bus transcript is printed.
  `primecortex goal "<text>"` persists a durable autonomy goal in the
  session row and runs one goal-prefixed turn (`goal show`/`goal clear`
  read/remove it). Before every mutating tool dispatch
  (`fs.write`/`fs.edit`/`git.commit`) the loop snapshots affected paths
  under `<cwd>/.primecortex/checkpoints/<session>/<timestamp>/…`;
  `primecortex rollback` lists/restores them. At session start
  `SOUL.md`/`AGENTS.md`/`CLAUDE.md`/`.hermes.md` from the cwd upward are
  injected into the system prompt (SOUL first, size-capped), prompts
  expand `@file`/`@dir/`/`@git-diff`/`@url:` inline, and
  `/personality <name>` (TUI) / `--personality` select the system-prompt
  prefix (`default` built-in, or a custom file via
  `$PRIMECORTEX_PERSONALITY_FILE` / `~/.config/primecortex/personality.md`).
- **Autonomous mode**: `primecortex run --autonomous` (and budget caps
  in `repl`) bounds multi-turn runs by turns/tokens/time; `--gate-cmd`
  exit 0 is the only success evidence — a budget is a limit, never a
  result (`primecortex-orchestrate::autonomous`).
- **Batch**: `primecortex batch <prompts-file>` runs one prompt per
  line with bounded concurrency and writes structured JSONL records
  (ShareGPT-shaped messages + outcome per task).
- **ACP sessions**: the wire-id → session mapping is a store column backed
  by a secondary index (idempotent v1→v2 migration with legacy title-marker
  backfill), so empty ACP sessions survive a restart and load/resume is a
  lookup, not a title scan.

## What does not exist (yet)

No invented features: no default-on vector memory (opt-in vector
ranking via `--vector` + a configured embedder exists — see below), no
OS sandbox for `shell.run`
(policy/approval confinement only; the PTY shell is a real terminal but
not a sandbox either), no browser download/bundling (`browser.fetch` needs
a locally installed Chromium via `PRIMECORTEX_CHROMIUM`), no image
generation or vision analysis without an operator-configured backend
(`image.generate` needs `PRIMECORTEX_IMAGE_CMD`, `vision.analyze` needs
`PRIMECORTEX_VISION_*` — both honest `Unsupported` otherwise), no TTS
audio without a local `espeak`/`piper`/`flite` binary (`voice.speak` is
real when one is installed and honest `Unsupported` when none is), no
browser-side voice dictation beyond the Web Speech API mic button in
the web composer (feature-detected, secure context required:
localhost or HTTPS in front of the binary) and the local whisper.cpp
hook (`voice.transcribe`), no HTTPS inside the binary (the web UI is
loopback/token-gated plain HTTP — a reverse proxy with TLS belongs in
front; `serve` remains the ACP stdio server), no cloud relay/discovery
for remote control (pairing + steer are loopback/token only), no GUI
automation without a real local backend (`computer.click`/
`computer.type` run the real `xdotool` only when `DISPLAY` +
`xdotool` exist and otherwise honestly return `Unsupported`;
`computer.screenshot` runs the operator template or an auto-detected
`grim`/`scrot`/`import`). Existing (since wave 6, contrary to older
wording): the Amazon Bedrock Converse transport (`wire = "bedrock"`,
SigV4-signed — tested against synthetic event-stream fixtures and the
official AWS SigV4 test vectors only, **no live-AWS verification**) and
model-assisted skill distillation (`extract_candidate_model_assisted`:
a configured provider summarises the transcript into the skill draft,
heuristic fallback, eval-gated promotion unchanged). No cross-harness
benchmark results.Benchmarks are logged honestly in `docs/BENCHMARKS.md` (measured so far:
debug-build median cold start 9 ms and release-build median cold start
7 ms, each over 5 runs on a shared host, 2026-12-09 / 2026-12-10; release
binary 17 285 984 bytes as built locally — see BENCHMARKS.md for method,
load and caveats).

## Architecture

```text
crates/
  primecortex-types       shared domain types (sessions, tools, memory, skills)
  primecortex-provider    Provider trait; OpenAI-compatible, Responses, Anthropic Messages, Bedrock, Gemini, fake; retries; role routing
  primecortex-tools       Tool trait + built-ins (fs, shell incl. PTY sessions, git, web fetch/search with SSRF DNS pinning, CDP browser.fetch, voice hook) + MCP dual-stack (2026-07-28 stateless + legacy session) stdio/streamable-HTTP client bridge with deferred tools behind `tool_search`
  primecortex-memory      SQLite store: FTS5 hybrid recall + knowledge-graph edges
  primecortex-skills      SKILL.md format, heuristic extraction, eval-gated promotion
  primecortex-core        Think-Act-Observe loop, compaction, guardrails, approvals, session store
  primecortex-orchestrate subagent waves (library), cron registry + heartbeats (library data)
  primecortex-acp         ACP stdio server for Dirigent
  primecortex-eval        offline eval scenarios, promotion/rank evals, perf measurement helpers
  primecortex-cli         `primecortex` binary: run/repl/tui/web/acp/serve + sessions/models/doctor/voice/memory/skills/schedule/eval/bench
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
`cargo deny check` is green (`deny.toml` RESOLVED note, 2026-12-10:
the MSRV 1.89 upgrade moved rmcp/rusqlite off the pinned advisories —
no new ignores); the remaining two ignores are chrono/chrono-tz
*unmaintained* (no vulnerability), documented in `deny.toml`.

License: Apache-2.0. See `LICENSE`. Docs: `docs/ARCHITECTURE.md`,
`docs/ROADMAP.md`, `docs/BENCHMARKS.md`, `docs/dirigent-integration.md`,
`docs/PROVIDER-MATRIX.md`, `docs/THREAT-MODEL.md`, `docs/SKILL-FORMAT.md`.
| `SSL_CERT_FILE` (standard) | Optional PEM CA bundle trusted in addition to bundled roots (for private CAs; rustls otherwise ignores it). Path is operator-configured, never hardcoded. |
