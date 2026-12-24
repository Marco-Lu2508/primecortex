# Changelog

All notable changes to PrimeCortex. Numbers are measured, with the setup named next to them.

## 1.9.4 — 2026-12-24

- **The built-in reviewer no longer orders the agent to undo right work.** It objected to things it could not see, such as a missing input file, and its note ordered every point to be fixed. It now sees the steps that failed, and its doubts have to be checked first. In the benchmark task where this happened, 2 of 9 runs ended with the right result deleted. With the change none of 15 did; one deleted it and wrote it again, and one refused to use the file it found instead of the missing one. The numbers are too small for proof.
- **The agent asks when only you can know something.** It used to search the computer, the browser history and other apps, for up to two minutes. It now looks in its memory and in old chats, then asks. In 60 chats without prior knowledge this took 43,000 instead of 146,000 tokens on average. One kind of question still makes it search too long: a request that hints at a restriction it does not know.
- First comparison with Hermes Agent on learning from chats: see `docs/BENCHMARKS.md`.

## 1.9.3 — 2026-12-24

- **The app learns from your chats.** It never did: learning was off unless a command-line switch was set, which the desktop app does not do. With the switch it would have learned only from every 10th turn of one agent, and the app builds a new agent per message. It would also have used the model from the program start instead of the chat's. Now every turn that did something is learned from, with the model of the chat: who you are and what you work on, how you want things done, and which way worked or failed.
- This takes one more model call per turn. Settings, Agent, "Learn from my chats" turns it off.
- **Learn from earlier chats:** a button on the memory page reads the chats from before, once, up to 40 at a time.
- Asked what it has learned, the agent looks into its memory instead of asking you to tell it what to save.
- Passwords and keys are left out before a chat is read. A web page cannot plant a standing wish.
- The memory page starts with what was learned; replaced entries are hidden.
- **Lists, headings, tables, italics and links in answers are shown as such.** They appeared as raw characters.

## 1.9.2 — 2026-12-24

- **Live calls connect again.** Every encrypted live connection (Gemini Live, Vertex, OpenAI Realtime, also the Discord gateway) crashed while it was set up, because two crypto libraries were linked and none was chosen. The call only said "Disconnected". Root certificates are built in as well now, for computers whose own list is incomplete.
- When a call cannot start or ends early, the reason stays on the screen.
- **Gemini Live 1 and Gemini Live Duplex 1.** Live 1 is the default for the Gemini API; both are in the list without a refresh. Duplex listens and speaks at the same time and uses Google's new Live Interactions protocol. It takes no typed text and is billed by the minute; hanging up ends the session at once. Tested against a simulated server, not yet in a real conversation.
- With "Automatic" and a chosen model, the service that has this model is tried first.
- **Several chats work in the browser at the same time.** All chats shared one browser session. Now the second chat gets its own tab in your browser (full access) or its own private browser. In the desktop app the tab of the chat you look at is in front, and the others keep working behind it.
- **A running chat no longer writes into the one you opened.** Its answers and tool rows appeared in the new chat, and a message there was treated as a note for a running task. Each chat now shows only its own turn, and you can go back and forth while they work.
- A chat whose agent is working opens at once, with everything so far. It stayed empty until the task was done.
- The chat list shows which chats work (green) and which wait for your approval (yellow). You get a notification for chats in the background too.
- Two chats cannot use mouse and keyboard at the same time; the second one is told to wait.

## 1.9.1 — 2026-12-23

- **Long tasks run to their end.** The app stopped after 25 steps without a word, because the server and the window used different names for that limit. The limit is 1000 now (Settings, "Max. tool steps per turn"; the old value in a settings file is lifted), and a task may take 24 hours instead of one. If a task does end early, the chat says why and has a "Continue" button.
- **Waiting is not a loop.** Looking at the same page again while an opponent thinks or a build runs was refused from the 6th time on and ended the task at the 10th, counted over the whole task. Now only looks that bring nothing new count, and more of them are allowed.
- The agent is told to finish the whole task, such as a game, instead of announcing its next step.
- **One pointer while the agent controls the PC.** The system's pointer is hidden and the agent's own one is drawn, also in Skydive. Touch the mouse and yours is back at once. It also comes back when the app crashes.
- **A page in the browser panel has exactly the size of the panel**, also when the app is zoomed. The agent can no longer make it wider than the panel, and a test size ends with the task.
- The model menu, the approval menu and the `+` menu stay inside the chat area. On the start page and beside the browser panel the top of the model menu was cut off. A failed model change says why.
- The app window itself no longer scrolls or bounces, only the lists in it.

## 1.9.0 — 2026-12-23

- **Desktop shell (Windows app): Appshots, pop-out chats, notifications, window keys.** Press both Alt keys (changeable, or off) to send the front window as a picture plus its readable text into the chat used within the last 60 seconds, else a new chat — you see and can remove it before sending; PrimeCortex itself is never captured and password fields stay out. Any chat can open in its own window (button in the chat bar) with "always on top", remembered size and position; closing it never ends the app. Finished turns and waiting approvals show a Windows notification you can click to open that chat (setting: always / only in background / never; approvals carry no tool arguments). Ctrl+[ / Ctrl+] navigate, Ctrl +/−/0 zoom, F11 full screen, Ctrl+Q quit.
- **Skydive and Computer Use ask per app, and never touch terminals.** Before every step the app finds the program the step would land in (by executable or app id, never by window title) and asks once — "Allow PrimeCortex to use <App>?" with Always allow — in the floating bar, so the main window can stay minimized. Terminals, this app itself, elevated windows and Windows security prompts are never controlled, in any mode. Steps that send, delete, buy or change security settings pause a few seconds with Cancel in the bar. The model declares them (`say`) and the app also reads the button under the pointer. Works the same with Gemini Live, OpenAI Realtime and ordinary chat models, and in `computer.use`.
- **The control bar is one compact field** (type or talk, microphone, waveform while listening, Stop), light and dark, de/en/fr. One icon beside the clock opens the app and its settings. Screen text replies (`screen.text`) with colours the user can ask to change.
- **Skydive settings**, completed: shortcut changeable at once, keep focus, always-allowed apps with remove, reset memory. `@Computer` and `@AppName` in the prompt steer desktop control. Voice is optional: start by typing, switch in the same call.
- **Settings are one list on the left and one row per setting on the right**, like in the ChatGPT app, and every change saves itself. Own background and text colour can be set; a text colour nobody could read is refused.
- The Appshot shortcut you pick is kept. Saving any other setting used to put it back to both Alt keys, and the approval mode could fall back to an older one the same way.
- Extra themes colour the whole app. Before, parts kept the standard greys, and the light theme had beige areas.
- The message box shows the active model from the start, fits beside the browser panel, and the side panel stays closed until you open it.
- Live calls send at most one picture per second, the most Gemini Live accepts.
- **Site permissions hold everywhere.** A page the agent opens, also through a redirect or a link, waits for your answer; before, it was cut off and stayed empty. "Allow once" lasts until your next message. One action asks once: agreeing to a call that names an address covers that site. A question you never answer no longer blocks the site for good. Downloads the agent starts are asked about too, including files a page makes itself.
- **Signing in:** the agent hands the page to you, waits, and sees nothing of that site until you press "I'm done". Then it goes on by itself.
- **Your own network works.** The agent can open, read and use pages of your router or home server, also on other ports: at once with full access, otherwise after you agreed to that address. Before, it was refused.
- **Full access asks nothing.** Sending, buying, deleting, history search and developer access still asked before. Only a sign-in waits for you, because you type it yourself. Sites you blocked in the settings stay blocked.
- Switching to full access also answers a question about a site that is already open. Such questions appear in the chat when the browser panel is closed.
- The history keeps each page under its own title. Entries used to get the title of the page before.
- The bar shows every stop. After Esc twice it could say "Watching" and offer Stop instead of Continue.
- Alt alone no longer freezes the window.
- **The built-in browser does what ChatGPT's does.** Address-bar suggestions from your own history (else Google search); Settings > Browser with history search/reopen/delete and clear-by-range; downloads to your Downloads folder with a choosable folder and "ask where to save"; agent permissions (Browse/Download/Upload) as ask/always/block with per-site exceptions, enforced in the backend on every path — a blocked site stays blocked even with full access, and page text can never grant itself anything; history search, submitting, buying and deleting ask first unless full access is on; annotate mode with Adjust previews that travel with your next message; developer mode (full CDP) off by default with a per-site approval; WebMCP site tools shown in the address bar and usable by the agent; take over / return control; and the browser shortcuts (Ctrl+T/W/Shift+T/L/R, Alt+arrows, Ctrl+Shift+C/.) also while a page has focus.

- **The web UI looks like the ChatGPT desktop app now.** Neutral greys, near-black (light) / near-white (dark) primary pill buttons, blue only for switches and focus, 14px/20px text. Slim sidebar (new chat, search, browser, plugins, chat list, profile row with the Skydive button beside it), one short question with just the message box, model and reasoning level in ONE control, quiet one-line tool rows, a small approval card (Always allow / Cancel / Allow, Esc/Enter), split/full side-panel buttons, settings as rows (title, one grey line, control right) with Light/Dark/System plus the extra themes, fonts and accent, and Ctrl+K command menu with an editable Ctrl+/ shortcut list. Everything removed from the first view stays reachable from the `+` menu, settings or the command menu; element ids the JS and tests use are preserved.

- **"Unrestricted access" works in the desktop app.** The button said it was on, but the server had refused: it wanted a second login, and the desktop app has none. The app's own window now proves itself with a key made at launch. Other programs, web pages and the agent still cannot switch it on. The same lock had blocked adding MCP servers and custom providers in the app.
- The button shows what the server applies, and says why when a change is refused. On a server with a login it asks for the password. Switching to full access also answers the question that is already on the screen.
- **Gemini Helium gets the thinking level you pick.** It was treated like Gemini 2.5 and got a token budget instead. The levels offered are the ones Google documents, `minimal` to `xhigh`.
- **You see when the agent controls your computer.** With `computer.use` the screen gets an orange frame, a line at the top says what the agent is doing, and its pointer is shown. Pressing Esc twice stops it. The frame does not take clicks and is not in the pictures the model gets.
- `computer.use` and Skydive can hold keys (`hold_ms`), press several at once and wait, which games need.
- When a model breaks off without text or a valid tool call, the agent asks it to go on, twice at most. Before, the turn just ended.
- Approved requests disappear from the chat; the tool card shows what ran.
- When a model thought but sent no text, the chat says just that. It used to claim that the provider never sends any.

## 1.8.1 — 2026-12-22

- **Every message after the first one waited 15 seconds before the model was asked.** A finished turn kept its lock while its replay was still available. The next message now starts at once.
- **Ask for it in the chat, no buttons needed.** "Open Gmail" opens it in the browser you see, with your logins, and in a new tab when you have a page open. With full access this needs no approval; otherwise you approve once and pages opened without asking stay in a separate private browser.
- **`desktop.skydive`** (Windows app): the agent switches Skydive on when you ask for it, hands over the task, and tells you when it could not start.
- **The browser panel shows the browser the agent works in.** Before, it could show the title of the agent's hidden page above the picture of yours. With two browsers open you can switch between them.
- `browser.close` leaves your own browser open.
- The agent sees the tools for this from the first request. Before, a model had to search for them first, and some answered "done" without doing anything.

### Reasoning
- **Claude's thinking is visible.** Claude 4.7 and later send empty thinking blocks unless a summary is requested; now it is, with an API key, on Vertex AI and on Azure. GPT models on the Responses API get the same (`summary: "auto"`); an endpoint that refuses the field is asked once more without it.
- **Models that keep their thinking to themselves** (Muse on Vertex AI) show how many tokens they thought, above the answer, instead of nothing.
- **The effort you pick is the effort that is sent, or you see the difference.** `max` reaches GPT-5.6, GPT-6, Claude and Muse unchanged, `xhigh` reaches Gemini 4 Neon, 4 Hydrogen and Helium. Where a model has fewer levels the chat shows it, for example `max → high`. Models without a reasoning setting no longer offer one.

### Models on Vertex AI
- **The model search finds partner models** (Claude, Grok, Muse and others), not only Gemini, and lists only what your project can call from its location. It checks with requests that are refused before anything is generated, so it costs nothing.
- The search works with a credentials file. It used to send the path of the file as the password.

### Other fixes
- Azure: the model search lists your deployments. It asked for them with an API version that no longer has that list.
- Grok's reasoning is part of the reported token usage. xAI counts it separately, so it was missing.
- The model search of your own providers works with keys given as `${VARIABLE}`.
- **Google Gemini works again with tools.** The Gemini API refuses tool descriptions with fields it does not know (`additionalProperties` and others), so every request with tools failed with error 400, and so did Gemini Live with an API key. Descriptions are now translated for Google, including those of MCP servers.
- Automatic mode no longer picks a Gemini Live model that can only transcribe or translate. The default is `gemini-3.8-live`; `gemini-live-1` was not available on Vertex AI in our tests.
- The offline fallback model for Google is `gemini-3.5-flash`; Google no longer offers `gemini-2.5-flash` to new users.
- GitHub Models is gone from the provider list. A `GITHUB_TOKEN` set for git no longer makes a model provider look connected.

## 1.8.0 — 2026-12-22

### Desktop app (Windows)
- **The Browser panel shows real pages.** Tabs are native WebView2 views owned by the app; the agent works in private tabs of the same browser and never sees your signed-in session unless you approve it.
- **Skydive: the model sees and controls your screen in a live call.** Start it next to the phone button or with Ctrl+Shift+Space, by voice or by typing. It clicks, types, scrolls and draws arrows and frames on the screen. Moving the mouse takes over, pressing Esc twice stops it.
- One running instance, a free port when the default is taken, and no process left behind after closing.

### Calls and desktop control with every model
- **OpenAI Realtime** next to Gemini Live, with the current protocol, pictures of the screen, interruption, and automatic reconnection.
- **Any chat model that can see images and call tools** works too. It gets the newest picture with every step; its answers are read aloud by the system voice.
- **Fallback:** "Automatic" tries the connected live models and then the active chat model, and says so in the call. A backend you picked yourself is never replaced by another company's.
- `computer.use` gives ordinary chats in the desktop app the same fast control, with an approval for each call. `computer.screenshot` now shows the picture to the model; before, it only returned a file name.

### Fixes for all providers
- Tool names are valid for OpenAI, Anthropic, Azure and Bedrock, which refuse names with dots.
- Bedrock receives images and PDFs, and consecutive messages of one role are joined.
- Text and tool calls in the final chunk of an OpenAI-compatible stream are no longer lost.
- When a model refuses images, the turn continues with text instead of failing.
- Speech, image and video tools use the keys saved in the app, not only environment variables.
- The model menu, its custom ID field and several labels no longer mix languages or styles.

### Changed
- `/api/live/openai/ws` is gone; `/api/live/ws` serves all call backends (`"backend": "openai"`).

## 1.7.0 — 2026-12-22
- **Windows `Setup.exe` Release Upload Fix:** Inno Setup already built `PrimeCortex-v*-x86_64-windows-Setup.exe` cleanly (~16.3 MB); moved to repo root before `upload-artifact` so the GitHub release publishes `dist/*.exe` alongside `*.deb`.
- **Claude 5.x (`5.5` / `5.6`) & Opus 4.7+ Adaptive Thinking:** `anthropic.rs`, `vertex.rs`, and `azure_foundry.rs` now send `thinking: { "type": "adaptive" }` + `output_config: { "effort": "low"|"medium"|"high"|"xhigh"|"max" }` (verified live against `claude-opus-5-6` on Vertex `global`).
- **GPT-5 / GPT-6 & Gemini Helium Support:** added reasoning-effort metadata in `models_dev.rs` (incl. `xhigh`) and `gemini-helium` `VideoClip` detection in `perception.rs`.
- **Hermes-Parity Modules (`media_guard.rs`, `tool_batch.rs`, `compression_guard.rs`):** inline media budget guard against HTTP `413` resets, per-ID tool-batch validation (malformed call no longer drops valid sibling reads) + serialization trace, canonical tool-ID pairing during compression, and blank-stop classification guard.
- **Zero-Cloud Desktop In-App Updater (`desktop/src/updater.rs`):** non-blocking GitHub Releases check showing a clickable banner pointing to the latest `Setup.exe` / `.deb`.
- **`skill.manage` (`agentskills.io` 2026 Best Practices):** validates YAML (`parse_skill_md`), rejects leaked secrets (`scan_skill_for_secrets`), warns over 500 lines, adds 1-level-deep `write_file`/`remove_file` (`references/`, `scripts/`, `templates/`), and embeds all 6 authoring rules in the tool description.

## 1.6.0 — 2026-12-22
- **Real Windows Installer (`PrimeCortex-v1.6.0-x86_64-windows-Setup.exe`) & Linux `.deb` (`PrimeCortex-v1.6.0-amd64.deb`):** Inno Setup modern wizard (EN/DE, Start Menu & optional Desktop shortcut, clean uninstaller, per-user install) and Debian `.deb` with `.desktop` launcher & icon — no bare ZIP as primary download.
- **Real App Icon (`desktop/assets/icon.ico`, `icon.png`, `desktop/build.rs`):** replaced the 189-byte placeholder with a supersampled SDF Copper-Graphite `P` icon (512px PNG + 6-layer ICO), embedded directly into `PrimeCortex.exe` via `winresource` and set on the OS window via `.with_window_icon(...)`.
- **Current December 2026 Offline Default Models (verified against live `models.dev`):** updated `catalog.rs` defaults to `claude-sonnet-5-6` / `claude-opus-5-6` / `claude-haiku-5-5`, `gpt-6.3-astra` / `gpt-6.2-sol`, `gemini-helium`, `grok-4.7`, `deepseek-v4-flash` / `deepseek-v4-pro`, and `anthropic/claude-sonnet-5.6`; also excluded `grok-imagine-*` from chat pickers.
- **Includes `v1.5.1` polish:** native child `WebView2` hides automatically behind open HTML modals/popovers; default model dropdown reads `chat_models_info` instead of unfiltered `models_info`.

## 1.5.0 — 2026-12-22
- **Real Native Child WebView in Desktop App (`desktop/src/main.rs`):** the right-hand Browser panel is now backed by a genuine GPU-rendered `wry::WebViewBuilder::build_as_child` (`WebView2` on Windows / `WebKitGTK` on Linux) synced on every `ResizeObserver` frame via `window.ipc.postMessage` — crisp HiDPI text, native scrolling, and instant CSS reflow while dragging (no blurry JPEG stream). Automatically yields to the live CDP view while the agent actively controls the shared browser.
- **Crisper Agent Browser Stream (`session.rs`, `input.rs`, `split-browser-a.js`):** raised screencast quality (`82` → `94`), screenshot quality (`75` → `92`), cap (`2560x1600` → `3840x2160`), DPR cap (`2` → `3`), and lowered resize debounce (`120ms` → `30ms`).
- **Removed `fake` / `fake-model` from UI & `/health`:** unconfigured installs now report `configured: false, provider: "none", model: ""` and display `"Connect provider"` cleanly instead of `"fake-model"` (never crashing).
- **Removed `github-copilot` entries:** removed `github-copilot` from `catalog.rs` (+ `"copilot"` alias) and the `api.githubcopilot.com/mcp/` preset from `integrations.rs`.

## 1.4.1 — 2026-12-21
- **Fix Windows & macOS browser auto-discovery (`launch.rs`):** `find_chromium_binary()` previously only checked Linux paths and called Unix `which`, causing `No Chromium found` on Windows even when Chrome, Microsoft Edge (`msedge.exe`), or Brave were installed. It now checks standard Chrome, Edge, Brave, and Chromium paths on Windows/macOS/Linux, uses `where` on Windows, and spawns Chromium with `CREATE_NO_WINDOW`.

## 1.4.0 — 2026-12-21
- **Unified Desktop App (`desktop/`, `tao` + `wry`):** replaced the separate `egui` clone so the desktop app now renders the **exact same full PrimeCortex UI** as Docker/Browser inside a single native OS window (no browser tabs, no address bar, own icon), silently starts the bundled `primecortex web` sidecar (`CREATE_NO_WINDOW` on Windows) and stops it cleanly on exit, and supports connecting to a remote/Docker server via `PRIMECORTEX_DESKTOP_URL` or `desktop.json`.
- **On-Demand Video Clips (`browser.clip`):** captures short bursts of browser frames and encodes compact MP4 clips via `clip_encoder` only when motion, animation, or timing matters (zero overhead on normal turns).
- **Self-Management Tools (`skill.manage`, `mcp.manage`, `settings.manage`):** mounted alongside `schedule.manage` across CLI, Web, Desktop, and chat gateways with path-traversal guards, masked MCP auth previews, and secret-free settings reads.
- **All remaining `v2` modules wired into `/api/v2/*`:** `office_writer`, `mail_dav`, `email_alias`, `call_bridge`, and `vector_acl`.
- Fixed Windows release linking (`advapi32` for `webview2-com-sys` ETW symbols), PowerShell `$LASTEXITCODE` check, and CI job display names (`Desktop app (linux)` / `Desktop app (windows)`).

## 1.3.0 — 2026-12-21
- **Embedded Native Browser (`desktop/src/embedded_browser.rs`, `--features native-webview`):** real zero-latency `wry` child WebView2 (Windows) / WebKitGTK (Linux) docked inside the right-hand panel of the native `eframe`/`egui` app, with a live `Native WebView` ↔ `Agent Live (CDP)` toggle.
- **Native Realtime Voice & Workspace Panels (`desktop/src/{voice_ws,audio_io,ui_workspace}.rs`):** live WebSocket client for both OpenAI Realtime (`/api/live/openai/ws`) and Gemini Live (`/api/live/ws`) with barge-in interrupt, PCM16/base64 realtime framing, plus native Skills, Tools, Contacts (add/delete), and Task Queue (enqueue/complete) panels.
- **Upgraded Desktop Deps & Faster CI/Release:** bumped `reqwest` to `0.13` and `tokio-tungstenite` to `0.30` (matching the root workspace); added `Swatinem/rust-cache@v2` to desktop CI/release jobs and reused prebuilt `primecortex` binaries instead of compiling them twice.
- **Backend Audit Fixes:** `action_ledger` state guards (`Completed`/`unknown` key errors), `turn_lock` on `GET /api/sessions/{id}`, `404` instead of `or_default()` in `update_provider_models`, `as_f64()` viewport parsing in `screencast.rs`, `primecortex_open_loops_total` & `primecortex_dlq_total` gauges on `/metrics`, and `ContactStore` quiet-hours lookup in `evaluate_comms_handler`.

## 1.2.0 — 2026-12-21
- **100% Native Rust GPU Desktop App (`desktop/`, `eframe`/`egui`):** replaced Tauri/WebView completely with a genuine native desktop application — zero WebView, zero embedded browser engine for the app UI. Features the `Copper Graphite` design system (plus `Tokyo Night`, `Catppuccin Mocha`, `Paper Light`), left chat sidebar with search & session management, streaming chat with collapsible reasoning & tool cards and inline approvals, **interactive Live Chrome viewport rendered directly onto a native GPU texture** (60-FPS JPEG frames via `/api/browser/ws/{id}`, mouse/scroll/keyboard/navigation, dockable split-pane beside chat or fullscreen tab), native Open Loops & DLQ, Control Plane, DLP & Meetings, and Settings panels, plus invisible local `primecortex` sidecar auto-start & clean shutdown.
- `release.yml` & `ci.yml`: build and package `PrimeCortex` native desktop + bundled `primecortex` sidecar (`PrimeCortex-v*-x86_64-linux.tar.gz` and `PrimeCortex-v*-x86_64-windows.zip`).
- Fixed stray duplicate `<body>` tag in `crates/primecortex-cli/src/web/ui/html/head.html`.

## 1.1.0 — 2026-12-21

Full `v1.1` → `v2.0` Pure-Rust parity stack (zero new root dependencies, verified with `cargo fmt`, `cargo clippy --workspace --all-targets -D warnings`, `cargo +1.89 check`, and unit/integration tests):

- **Proactive runtime & teams:** `OpenLoopStore` + `L0..L3` `AutonomyTier` (`/api/loops`), webhook→proactive routing (`/api/proactive/event/{id}`), `daemon_proactive` inspector (`/api/v2/daemon/proactive`), `teams_policy` (`CostBased`/`CapacityBased`/`Hybrid`, `read_only` tool stripping, `tool_allowlist`, `max_concurrent_slots`), shared `TaskQueue` with leases/retries/artifact refs (`/api/v2/tasks`).
- **Comms, telephony & gateways:** Nextcloud Talk P0 TTS WebDAV+OCS upload fix, Twilio form-encoded `send_sms`/`start_call`, Telegram inline buttons/edit/callbacks (`CallbackAction`), `ContactStore` & `CommsPolicy` (approval, rate limit, quiet hours, recording-consent disclosure), `CallSession` state machine, meeting action-item extractor (`/api/v2/meetings/extract`), native `home-assistant` connector, CRLF-safe RFC-5322/iCal/CalDAV builders, email alias routing.
- **Perception, security & governance:** `PerceptionMode` router (`/api/perception`), `FrameRingBuffer`, loopback-only CDP WebSocket URL guard, `DataResidencyPolicy` + URL locality inference, `AirGapPolicy` + SHA-256 manifest verifier, `ActionLedger` + DLQ (`/api/dlq`), SHA-256 `AuditChain` (`/api/audit/verify`), `dlp_firewall` + anomaly detector (`/api/v2/dlp/scan`), `rbac` (`/api/v2/rbac/check`), `VersionStore` (`/api/v2/versions`), GDPR `forget_topic` (`/api/v2/forget`), RFC-6238 HMAC-SHA256 TOTP & revocable agent identities, sandbox egress validator.
- **Finance, RAG, docs & control plane:** exact `i128` `finance_math` (`/api/v2/finance/reconcile`), pre-retrieval ACL `AclVectorIndex`, formula-safe CSV / escaped HTML / argv-safe `ffmpeg` helpers, A2A atomic task persistence, `meta_supervisor` (`/api/supervisor/bottlenecks`), `health_watchdog` (`/api/health/watchdog`), Prometheus `GET /metrics`, self-contained `GET /control-plane` web console, and standalone `desktop/` Tauri 2 companion scaffold. See [`docs/V2-ARCHITECTURE.md`](docs/V2-ARCHITECTURE.md).

## 1.0.0 — 2026-12-20

First stable release of PrimeCortex — a single-binary, 100% Pure-Rust
agent harness backed by CortexDB, verified across Bank v3 (`111/111`,
`100.0%`), all 6 CL-Bench continual-learning tasks (including Docker
tasks `codebase_adaptation` and `sales_prediction`), real Chromium CDP,
and 6/6 CI checks.

- **Compact prior observation history & wider search snippets (T63, `f7b7a6b`).**
  Turn setup surfaces up to 16 older compact raw `(request, feedback)`
  observations (bounded to 4,800 chars, omitting stale `Attempt` echoes
  and preferring the distinctive instance tail after `\n...\n`), and
  `session.search` widens its snippet window from 1,200 B to 2,000 B while
  preserving legacy tie-break parity. Measured on CL-Bench
  (`meta/muse-ember-1.1`): `database_exploration` reached an all-time
  high **21.40** (gain **+13.27**, score **0.5350**, **3.33M** tokens);
  `codebase_adaptation` gain rose to **+2.00** (14.625, score **0.7697**).
- **Instance-tail request summarization & clean memory (T62, `0c0a933`).**
  Episode summarization preserves the distinctive instance tail alongside
  the prompt head and prevents hallucinated/one-off boilerplate pollution.
  On `blind_spectrum_monitoring`, gain rose **+17.39 -> +24.93** (score
  **0.4961**) with **2.4× fewer tokens** (8.12M -> 3.43M) and **>2× faster**
  wall time (31 min -> 15 min).
- **Dedicated episode token budget (T61, `36b4dd5`).** Episodes now draw
  from their own `episodes_tokens` budget after `task_start` lessons so
  facts and episodes no longer evict each other. `codebase_adaptation`
  improved from 13.725 (0.7224, 230 calls) to **14.700 (0.7737, 191 calls)**,
  surpassing both ICL (0.761) and Hermes.
- **DegenerateGuard JSON-array fix (`d2e4b9d`).** Raised
  `DEGENERATE_WORD_NGRAM` from 4 to 8 so legitimate structured JSON arrays
  pass without false aborts while real repetition cycles still abort and
  retry; `sales_prediction` completed 12/12 (10.79, gain +4.87, score
  0.899, 3.09M tokens, 27 min).
- **Conservative billing & privacy cleanup.** Neutralized internal comment
  wording in `primecortex-eval` and added `docs/benchmarks/v1.0.0/` with
  neutral `provider_slug: "openai-compatible"` rows.

## 1.0.0-rc.2 — 2026-12-17

Second release candidate: lessons now transfer and are attributed
by measured utility, external feedback and verdict episodes feed the
learning store, facts are sequence-recency ranked with drift demotion,
side calls survive reasoning-model output caps, `run --session` /
`--continue` resume sessions non-interactively, an independent review
gates clean finishes, and browser steps are more efficient (cua
digest, frame parity, per-action key errors); string slicing is
audited and lint-denied.

- **Browser step efficiency (W6 T59).** `browser.cua` results now
  carry the bounded page `digest` after a successful batch (not on
  handoff or hard-error), so no follow-up snapshot step is needed;
  `browser.snapshot` inlines same-origin `[frame …]` blocks in its
  `text` with a `frames` field, and the `browser.open` `full` AX
  `state` appends the same blocks, so `state`/`snapshot`/`digest`
  agree on iframes. The full open hint now says to act on a
  complete digest directly (poll with `browser.wait {change:true}`
  only when expected content is missing). The `browser.run`
  `actions` schema documents `wait_for` `change`/`stable_ms`/
  `ignore_selector`/`timeout_ms` with examples, and unknown-key
  errors on `browser.run` actions name that action's allowed keys
  instead of the full union (rejection stays strict).


- **Sequence recency + drift demotion (W6 T58).** Recency is
  now per-scope sequence steps (BM25 + 0.5*exp(-age/20)), the
  4 most recent episodes always inject, facts/lessons show
  age labels with a recent-evidence-wins rule, and items
  contradicted twice within 10 steps stop injecting until
  re-confirmed (`episodes_recent` config). See section 15.
- **Episodic exemplars (W6 T57).** Every verdict with feedback
  stores one compact episode (request, attempt, outcome,
  feedback verbatim) in a workspace-scoped keyspace; turn
  setup injects the top-3 most similar earlier episodes
  (BM25 + recency, corrected episodes preferred, current
  session excluded) in ~1500 tokens after the facts block.
  Retention 500/scope (oldest passed evicted first). New
  `memory episodes` CLI and `episodes` / `episodes_k` /
  `episodes_tokens` config. See `docs/LEARNING-SYSTEM.md` §15.

- **Facts that transfer (W6 T56).** A generic durability gate
  refuses one-off result facts/corrections (`one_off_result`
  ledger reason; mixed texts keep only the reusable clause),
  the reflection prompt requires transfer to other requests,
  duplicate facts merge with confidence reinforcement
  (0.5 to 0.9), and injection capacity rises to 12 facts in
  ~1200 tokens ranked by relevance x confidence x recency
  (`feedback_max_facts` / `env_facts_max` / `env_facts_tokens`).
  On the 20 live facts: 9 refused, 9 kept, 2 mixed.

- **Side calls survive reasoning models (W6 T55).** Every side
  call (feedback reflection, reflect, distill, compaction,
  profile, playbook/ExpeL, skills, titles, auto-review) now
  uses one budget policy: floor 4096 (`side_call_max_tokens` /
  `PRIMECORTEX_SIDE_CALL_MAX_TOKENS`), `reasoning_effort = low`
  when unset, and one retry at 2x (cap 16384) on empty-at-cap
  replies, traced as `side_call_budget_exhausted`. Small caps
  (64-1024) previously emptied every reflection on reasoning
  models. See `docs/LEARNING-SYSTEM.md` §16.

- **Verdicts without a known outcome (W6 T54).** `learning
  verdict --feedback ...` without `--passed`/`--failed` (or
  explicit `--outcome unknown`) records an unknown outcome:
  utility counters stay untouched, and the feedback reflection
  (`External verdict: unknown — judge from the feedback`) runs
  under `auto`/`on`. The reviewer first emits `OUTCOME:
  passed|failed|unclear` (recorded for reporting only, never
  feeding counters); failed/unclear stores lessons/facts/
  corrections as before, passed stores FACT lines only
  (facts-from-successes). See `docs/LEARNING-SYSTEM.md` §15.

- **Learn from external feedback (W6 T53).** `learning verdict`
  carries `--feedback`/`--feedback-file` (4 KB cap) and
  `--needs-reflection`; a failed verdict (or an explicit flag)
  runs one reviewer call over the transcript tail + feedback,
  distilling at most 3 typed items — lessons through the
  T44/T52 write gates, workspace-scoped environment facts and
  corrections (supersede-on-contradiction, so schema drift
  replaces old facts). Facts inject at turn setup (max 8,
  currently-valid only) under a labelled block. `run
  --feedback` and the `Feedback (passed=...):` message prefix
  give the same path in-session. Config:
  `feedback_reflection = off|auto|on` (default `auto`). See
  `docs/LEARNING-SYSTEM.md` §15 and `docs/CONFIG.md`.

- **UTF-8 boundary audit (W6 T50).** Shared helpers
  (`floor_char_boundary`, `ceil_char_boundary`, `truncate_bytes`,
  `truncate_chars`, `offset_preserving_lowercase`) now live in
  `primecortex-types::text`; `session_store/search.rs` reuses them.
  Every production string slice was audited: proven-safe sites
  (`find`/`char_indices`/`len()` on the same string) carry a narrow
  `#[allow(clippy::string_slice)]` with a `SAFETY-UTF8:` proof, and
  `clippy::string_slice` is denied workspace-wide so new slices
  must justify themselves. Fixed panic sites include fixed-byte
  URL/hash cuts, `-pä` flag parsing, `contains_word` search
  offsets, snippet end windows, and lowercase-copy index reuse.
  Pinned by multi-byte (`ä♣😀中`) panic-proof tests at every
  offset/limit 0..=40 for the truncating/snippeting scanners.

- **Lessons worth keeping (T44, write side).** Lessons gain
  optional structured parts (`situation`/`action`/`why` plus an
  evidence pointer `{session_id, turn, first_step, last_step}`;
  pre-existing rows load and render verbatim). Task parameters
  generalise at write time into role slots
  (`shop-<year from the task>.html`, `--id <id from the task>`);
  a bare `<value>` never reaches stored text. Auto-detected
  lessons become injectable only with contrast evidence
  (in-turn recovery, a costly shortcut over the scope p50, or
  recurrence across ≥2 sessions in the same scope); otherwise
  they store as `candidate` rows (never injected,
  `memory lessons --candidates`). Every refusal lands in a
  rejected-lesson ledger (`memory lessons --rejected`) that all
  writers consult, with `ledger_reject` exposed for attribution
  demotions. The remaining junk shapes are refused: batch/meta
  retries with generic-container keys (`browser.run`, `keys:
  actions`), retry-only actions, and entry-page-only paths
  (`index.html`). See `docs/LEARNING-SYSTEM.md` §14.

- **Lesson attribution that moves (W6 T46): followed detection now

`run --session` / `run --continue` (W6 T49): `primecortex run
"<prompt>" --session <id>` now continues the existing session
non-interactively — the REPL restore path loads its history,
the prompt runs as the next turn, and the turn persists into
the same session id (reported by the text `session:` line and
the JSON `done` line). Previously `--session` parsed but was
ignored, so every `run` started a fresh session. An unknown
or unparseable id exits 2 with a named message and creates
nothing. `run --continue` does the same for the newest
session for the current `--cwd` in the data dir (exit 2 when
there is none). Composes with `--autonomous`, `--fake`,
`--data-dir` and JSON mode; compaction/token budgets and
lesson injection treat the continued turn as a new turn of
the same session, and `learning verdict --session <id>`
still applies once per session — its verdict covers the
whole continued session.

Lesson attribution that moves (W6 T46): followed detection now
matches lesson action tokens against tool calls (name +
arguments) after injection — the CI lesson followed via
`./ci/test.sh --fast` counts. External session verdicts
(`record_session_verdict` library API and
`primecortex learning verdict --session <id> (--passed|--failed)
[--steps N]`, idempotent) attribute efficiency-aware
helpful/harmful/ignored outcomes against a scope baseline into
a separate lesson-utility keyspace; selection ranks by
posterior utility with redundancy penalty, early stop and one
probation exploration slot. The harness-bench learning runner
feeds each grade back as a verdict. See
`docs/LEARNING-SYSTEM.md` §14.

Independent review at completion (W6 T45): before a clean final
answer is accepted, a workspace-changing turn may run one
fresh-context critic call (same model, no tools, no history)
fed only the task, unified diffs of the changed files (≤ ~6k
tokens, truncation recorded) and the executed commands with
exit codes and output tails — never the agent's prose. The
critic answers `{"verdict":"ok"|"issues",...}` with ≤ 3 issues;
malformed replies count as `ok`. On `issues` the findings are
injected as one system-style note for one revision round
(second cycle only with `review_rounds = 2`). Trigger:
`review=off|auto|on` (default `auto`; also `--review`,
`PRIMECORTEX_REVIEW`, routing-config and harness.json keys):
`on` always reviews a changed turn, `auto` skips turns whose
verification passed after the last edit and single-new-file
answer turns. Critic tokens fold into turn/session/bench
usage; the `review` trace event (verdict, issues, tokens,
truncated, skipped_reason) lands in eval trace records, the
`run --mode json` stream and session exports. Details:
`docs/CONFIG.md` §Independent review.

## 1.0.0-rc.1 — 2026-12-16

First release candidate on the road to 1.0.0. The release train
covers: CortexDB, the pure-Rust embedded store now faster than
SQLite on every bench row (WAL + BM25 + knowledge graph, hash
point index, adaptive preallocation — a fresh store costs
~256 KiB of real disk instead of ~8 MiB; round history in
`docs/benchmarks/HISTORY.md`, current methodology and results
in `docs/BENCHMARKS.md`); learning, with lessons that transfer
across workspaces by subject, a shared validator that refuses
junk, and a measured learning effect on the Bank-v3 learning
track; the browser, speaking CDP over a pipe transport by
default (`--remote-debugging-pipe`, TCP opt-in) with
`browser.run` batching, `browser.find` site search,
`browser.wait` change waits and selectable result shapes
(`full`/`lean`/`outline`); the quality wave, which closed every
deferred review finding (no production `unwrap`/`expect`,
workspace clippy gates); and CLI hardening, where `--help`/`-h`
on every command path prints usage and runs nothing.

Help never runs anything (W5 T43): `--help`/`-h` anywhere before
a `--` separator now prints the command path's usage and exits 0
before any handler runs — no files created, no store opened, no
server/browser/model touched. This covers nested forms that
previously ran (`bench harness --help` ran the fake bench and
wrote `results/results.jsonl`). The one exception is `run`
(CLI-35): a help token after the prompt positional is prompt
text, so `run "say hello" -h` still runs the turn, while
`run --help` before any prompt prints usage and `run -- -h`
passes a literal `-h` prompt. `auth`, `handoff`, `oauth`,
`vault` and `a2a` gained the dedicated usage lines they lacked.

Web navigation lessons (W5 T42): discovered browser chains now
read link texts from nested digest payloads (`digest.links`,
`extraction.digest.links`) and from structured digest text
(markdown links and heading/list/button markers stripped), and
count every hop of a multi-action `browser.run`; T37 hygiene
refusals (output-only, garbled, meta-tool) are unchanged.

Browser result shapes (W5 T41): `PRIMECORTEX_BROWSER_RESULT_SHAPE`
(env or the `browser_result_shape` config key in `harness.json`)
selects the `browser.open`/`browser.run`/`browser.wait` payload —
`full` (default, unchanged: AX `state` + `digest` + long `hint`),
`lean` (`digest` only plus safety fields, no `state`/`hint`), or
`outline` (Hermes-style AX outline with roles, hrefs, heading
levels, form-field names and `[#id]` refs resolving in
`browser.cua`/`browser.run`, same-origin frame text inline) —
each optionally `+hint` for a ≤120-char hint emitted only on
empty pages. Unknown values fall back to `full` with a warning.
Same-origin frame text is inlined into `digest.text` between
`[frame <src-path>]` markers in `full`/`lean` (details:
`docs/BROWSER.md` §Result shapes).

CortexDB disk footprint (W5 T1J): segment creation now
zero-writes a small 256 KiB initial window instead of the
fixed 8 MiB window, and the commit writer extends it ahead
of the logical end in geometric steps (doubling, capped at
8 MiB) with the same ordering and peer-append alignment as
before, so a fresh store costs ~256 KiB of real disk instead
of ~8 MiB while the 64 MiB apparent preallocation and the
on-disk format stay unchanged. The window is tunable via
`Options::prealloc_initial_bytes` / `prealloc_max_bytes`
(`0` = defaults). Measured fresh-store segment real size:
8,388,608 B at a998bde vs 262,144 B at the T1J head (details:
`docs/benchmarks/HISTORY.md` §Disk footprint).

Close-safety round (W5 T40-D): launched Chromium now speaks CDP
over `--remote-debugging-pipe` (fds 3/4) by default instead of an
unauthenticated loopback TCP debugging port; TCP remains an
explicit opt-in (`PRIMECORTEX_BROWSER_CDP_TRANSPORT=tcp`), the
attach-mode transport, and the non-Unix path (details:
`docs/BROWSER.md` §CDP transport). Durable memory writes after
untrusted content are quarantined until human-confirmed
(`memory.confirm`), and `memory.forget` requires approval
(LEARN-9; `docs/LEARNING-SYSTEM.md`). The `refine --apply` gate
now runs the `builtin_v2` artifact scenarios (file-state checks
in fresh temp workspaces) instead of the single text-turn
contract (LEARN-10). The shell verify machinery moved from
`shell.rs` into `shell_verify.rs` unchanged (B17).

Agent efficiency round 3 (W5 T38): digest text is now rendered
with light markdown structure (headings `#`–`######`, `- ` list
items, `> ` blockquotes, `| a | b |` table rows, `[button: …]`
for non-link buttons) everywhere page text is produced —
`browser.open` digests and the repeated-open cache, `browser.wait`
digests and change deltas, `browser.run` extraction,
`browser.snapshot` text and `browser.find` snippets — so an
arrived `<h2>` is visibly present content next to a still-loading
paragraph. Read-only browser surfaces (`extract`, `wait_for`,
`browser.wait`, `browser.find`, `browser.snapshot`) ignore
unknown argument keys with a `warnings` entry and run with
defaults, while mutating actions/tools stay strict.
`fs.write`/`fs.edit` results are self-verifying: they carry
`content_preview` (first ≤240 chars of the real file content
after the write, `null` with `binary: true` for binary content),
`lines`, and for edits the `edited_region` (replaced span ±1
line), so the follow-up verification read is no longer needed.
Details: `docs/BROWSER.md` §Structured digest text.

Lesson quality (W5 T35): pattern-(c) lessons now learn the
navigation path or nothing — browser lessons carry the link
texts and path pattern that led to the answer page, workspace
lessons the files/commands of the final calls; tool-name chains
are refused. Pattern-(a) retries refuse plumbing-only changes
(session/timeout/ids, paths merely made absolute). One shared
validator (`validate_lesson_text`, enforced in `upsert_lesson`
for every non-force writer) refuses raw tool-output/JSON echoes,
tool chains and plumbing-only texts; sub-trajectory lessons are
now guidance naming the fix calls instead of excerpt echoes.
Agent-reported and positively attributed lessons rank above
auto-templated ones, up to 3 serve per turn within the existing
budgets, and probation never starves agent-reported lessons;
lessons injected-but-unfollowed in over-p50 turns demote after
2 such turns. Inspection is truthful: `memory lessons` lists
the lessons table across all scopes (`--scope/--json/--limit`,
insights and lesson entries in their own sections), the CLI
opens bench-layout stores (`memory.db`) when no CLI-layout
store exists, and `learning report` counts injection totals
from the lessons-table counters. Details: `docs/LEARNING-SYSTEM.md` §12.

Lesson transfer and hygiene (W5 T37): agent-reported lessons
that name an existing workspace executable or file now store
under a subject scope (`subj:<rel>` plus the writer fingerprint
as a secondary key) and serve in later workspaces where that
subject exists — exact-fingerprint matches still rank first,
and attribution demotion covers subject-served lessons. Path
lessons list only complete, well-formed commands from
successful shell runs: compound commands split into segments
shaped on their own (no `;`/`---` fragments, no lone flags, no
flags merged across a pipeline), and files the agent itself
created or overwrote in the turn never count as navigation.
Patterns (a) and (c) never produce lessons about
bookkeeping tools (`memory.*`, `skill.*`, `todo.*`, reflection
tools — one catalogue in `primecortex-memory`); the shared
validator refuses meta-tool, garbled-command and output-only
path texts, and `memory lessons --prune-invalid` removes them
from older stores. Details: `docs/LEARNING-SYSTEM.md` §13.

Browser default-session consistency (W5 T36): every `browser.*`
tool now shares one default-session resolver (explicit `session`,
else the turn's last-used browser session, else the agent session
id's own session, else the `"shared"` session `browser.open`
creates, else a `NotFound` naming `"shared"`), fixing live-trace
failures where `browser.snapshot`/`browser.wait` without `session`
answered `browser session "<agent-session-id>" not found` after a
`"shared"` open. Every `browser.wait` result and `browser.run`
`wait_for` entry carries the bounded current page `digest` (open
caps), and a `change` timeout adds a hint that the page text did
not change during the wait (the content may predate the wait).
Browser argument/action keys are tolerant (surrounding whitespace
and trailing `:` trimmed, `"change:"` parses as `change`); unknown
keys are still rejected with the allowed-key list. Details:
`docs/BROWSER.md` §Default session.

Browser efficiency round 2 (W5 T34): `browser.wait`/`wait_for` gained
visible-text `change: true` waits (delta vs call-start text incl.
same-origin frames, `stable_ms` stability window default 300/max 5000,
`ignore_selector` exclusion) so unknown delayed content arrives in one
call; `network_idle` now means no in-flight CDP Network request for
the quiet window (readyState only as a labelled fallback,
`idle_via_events`). New `browser.find`: bounded same-origin BFS site
search (GET only, ≤25 pages/≤3 hops/≤5 matches, guard+consent parity
with `browser.open`, read-only flags), added to the Smart URL prefetch
(schema 1683 chars ≈420 tokens). Repeated opens of an unchanged page
return the cached digest (≤8/session, hash-revalidated, cleared on
click/fill/submit/cua). Tool/prompt guidance now prefers digest and
`follow_link` URLs, `browser.find` and `browser.run` over coordinate
clicks (`browser.cua` = canvas/non-DOM fallback). Details: `docs/BROWSER.md`.

Runaway output guard (W5 T33): model calls now carry a default
per-call output cap of 16384 tokens (`--max-output-tokens`,
`PRIMECORTEX_MAX_OUTPUT_TOKENS`, routing-config
`max_output_tokens`; `0`/`None` = provider default), down from an
unbounded provider default that produced single 66k-token steps
in live bank rows. Length finishes recover instead of ending the
turn: truncated tool batches are never executed (split-large-writes
hint), partial text is kept and nudged to continue, at most 2
recoveries per turn, then an honest `output_truncated` stop. A
streaming repetition guard (4-word n-gram >10 in 400 words, line
>10 in 40 lines, 128-char / 256-whitespace runs) aborts degenerate
streams, discards the tail, retries once with a corrective note,
then stops as `degenerate_output`; aborted partial output folds
into token budgets (chars/4). Per-turn counters
(`max_step_output_tokens`, `finish_length`, `degenerate_aborts`,
`truncation_recoveries`) ride the turn outcome into bench row
notes and `run --mode json` done events. Responses-wire
`incomplete`/`max_output_tokens` now maps to the canonical
`length` finish. Details: `docs/CONFIG.md`.

Learning actually learns from discovered procedures (W5 T32):
clean turns now mine one lesson per pattern — a failed call
followed by a changed-argument success of the same tool/program,
a verification that failed then passed, or a ≥6-call exploration
compressed to its short final path — distilled to
"When <trigger>, <action>" form (reflector draft on live arms,
deterministic template on fake/offline) behind hard guards (no
secrets, no answer values, no absolute temp paths, no ports).
Lessons are scoped by turn-start structure fingerprints
(workspace: sorted top-level names + executable names, cwd
excluded; web: path pattern + title tokens, port excluded) so
instance 1's lesson serves instance 2 in a different temp dir on
a different port, and never on a structure mismatch.
`memory.add` (kind=lesson) writes into the turn's attached
learning store and is eager under Smart. Store anti-junk:
normalized-text+scope dedupe and a 50-per-scope cap. The bench
learning counter is fixed (`.cdb` path rule, all scopes,
`lessons+/reflections+/playbook+` deltas) — earlier `lessons+0`
rows and learning-track deltas were a counting bug / noise (see
`docs/BENCHMARKS.md`). Offline two-instance injection proof in
`primecortex-eval/tests/harness_bench_learning.rs`; details in
`docs/LEARNING-SYSTEM.md` §11. Review follow-up: workspace
lessons are keyed by subject (the relative program/script path,
served where that subject exists) with the fingerprint kept as
a precision tag; web lessons serve at observation time on the
first successful browser.open/browser.run result (path + title,
never path-only at turn start); pattern-(a) lessons carry the
changed flags including enumerated values (`--format=json`),
and pattern-(b) templates name the full passing command.

CortexDB round 5 (T1I): Full single-put at 20 KB no longer
loses to SQLite (1.83× in the loaded-host A/B, was 0.88×) —
segment creation zero-writes+syncs the first 8 MiB window
and the commit writer extends it ahead of the logical end,
so frame writes land in already-allocated blocks instead of
charging block-allocation metadata to each commit's sync
(~350 µs → ~140 µs at 20 KB on the bench filesystem; crash
tests in `tests/prealloc.rs`, red/green proven). CRC32C
gains a runtime-detected SSE4.2 hardware path (~10 GB/s vs
~1.8 GB/s slicing at 20 KB, identical digests, slicing
fallback kept). Point reads use a new per-table hash point
index mirroring the ordered maps (inline bytes duplicated,
file values as locators), maintained two-phase at frame
apply and rebuilt lazily on first read after a snapshot
load (snapshot-open no longer pays the ~500 ms/1M-entry
build); frame apply also takes a collect bulk-build for
≥250k-op ascending put runs to fresh unobserved tables.
Review fixes: replay-open defers the index build the same
way (was +47%), snapshot-open bimodality from rebuild
churn is gone, and the index duplicates only values
≤64 B (larger inline values are locators; bulk index
cost +362 → +162 B/key).
Full 2 KB reaches 1.78× (was 1.05×); point_get, scan, bulk
and Normal 20 KB targets are not all proven under the
loaded measurement host — see the T1I section of
`docs/benchmarks/HISTORY.md` for the full table, ranges and
per-row load sensitivity. No on-disk format change
(compat probe verified both directions vs `7c2e656`).

Batch output order restored (CLI-34 follow-up): `primecortex batch`
again writes JSONL records in input order — a record is streamed
as soon as it and all earlier-index records have completed, with
out-of-order completions held in a reorder buffer bounded by
`max(4 * concurrency, concurrency + 64)` spawned-but-unemitted
tasks (so a slow head does not stall running concurrency; a
panicked task's record takes its input-order slot, and a broken
pipe still stops consumption).
Regression tests pin the callback order when task 1 finishes
before task 0.

Browser efficiency (W5 T31): two new tools close the browser step
gap measured against a one-call navigate+wait+extract harness.
`browser.run` executes up to 12 guarded actions in one call
(open, click by text/role+name/selector, fill, submit, wait_for,
follow_link, extract) and stops at the first failure with
per-action status plus a bounded final extraction; every guard is
the single tools' own (private-origin/allowlist navigation,
consent policy that never auto-accepts, the irreversible-label
gate on click/fill/submit/follow, redaction). `browser.wait`
polls one condition (text, selector, URL, network idle) inside a
single call (default 10 s, max 30 s) instead of one model step
per re-poll — a delayed notice is now one wait plus one
extraction. `browser.open` results carry a bounded digest
(visible text ≤ 2 000 chars, ≤ 24 deduplicated links, ≤ 6 forms
with field names/labels/types, ≤ 4 same-origin frame texts,
capped in JS and again in Rust) so the next link or field needs
no snapshot step; a fake-CDP test pins the default open result
at ≤ the previous size + 25%. Under the Smart profile, a user
turn containing an `http(s)://` URL pre-activates the browser
family (8 tools, 14 599 chars of schemas; still ≈ 30 636 chars
deferred vs the 45 235-char Rich prefix over 53 builtins) so the
first request advertises `browser.open` without a `tool_search`
step. Fake-CDP scenarios (delayed text, 3-page link chain, form
submit with result page, iframe and table extraction) assert one
browser call per flow, and red/green parity tests prove guarded
actions block identically through `browser.run` and the single
tools. Details: `docs/BROWSER.md`.

Hygiene round (T29): the 22 production `unwrap`/`expect` sites on
integ `fcb3610` are replaced with non-panicking code — the eval
trace recorder recovers from a poisoned lock (`PoisonError`
into-inner) instead of wedging every later trace call after one
panicking thread (red/green poison test), plain-data serializations
fall back or map into the crate/command error, and invariant
expects became pattern matches. `clippy::unwrap_used` and
`clippy::expect_used` are now denied workspace-wide
(`[workspace.lints.clippy]`, `[lints] workspace = true` in every
crate, `clippy.toml` still allows them in test functions; the
`panic` lint stays allowed for now — dozens of `unreachable!`
match arms in the providers would need a redesign pass). The
committed CortexDB A/B raw samples (1.26 MB) are replaced by
compact per-row summaries (74 KB total; `scripts/summarize.py`,
and `scripts/ab.sh` now writes the compact summary directly) —
raw samples stay out of git and are reproduced with `ab.sh` at
the SHAs named in `docs/benchmarks/HISTORY.md`. Browser sessions are now
closed at `repl`, `tui`, `acp` and `daemon run` end as well
(whole-command drop guard: browsers stay open between repl turns
and daemon ticks), with fake-Chromium tests proving the child is
reaped and the ephemeral profile dir removed for `repl` and
`daemon run`. Lint policy: `CONTRIBUTING.md`.

Task bank v3 + learning-effect track + one fixture server (T30):
bank v2 tied at 36/36 across harnesses, so v3 keeps its 12 tasks as
a regression subset and adds 25 harder ones (37 total) — multi-page,
form-POST, delayed, consent-overlay, iframe and table browser tasks;
three Python code tasks whose tests are restored pristine from the
bank before scoring (agent edits to tests cannot change the verdict);
two recovery tasks and two multi-step shell tasks. The answer-leak
gate now covers every kind (case/whitespace-normalized,
digit-grouping aware, per-check `allow_in_prompt` exemptions) and the
v2 shell prompts that stated their answers were rewritten. Fixture
serving is unified: `primecortex bench serve-fixtures` serves a
task's `site/` with declarative `routes.toml` POST handlers, delays
and per-seed confirmation codes — the same server code the runner
uses in-process, so both arms see byte-identical sites. The new
`bench harness --learning` track runs three task families × 4
instances in persist (shared data dir) vs fresh (per-instance data
dir) arms, with per-family instance-1 vs 2..N summaries; offline it
is plumbing-verified with scripted providers (a lesson written after
instance 1 is visible in instance 2's request under persist, absent
under fresh). No live numbers are claimed; the orchestrator runs the
live v3 passes. `primecortex bench score` scores an existing
post-run workspace with the identical check code (temp copy,
pristine-restored, per-seed code substitution, `--tools` name
mapping), so the manual arm needs no manual judgement.

Smart-profile browser loop + Chromium leaks + bench honesty (T28):
fixed the default-profile (`smart`) search loop — the turn loop's
cached tool definitions only refreshed on the registry deferred
layer's hidden count, so tools activated by `tool_search` (Smart
deferred proxies) never reached the next request and the model
searched forever; the refresh now keys on a fingerprint covering
every activation store, the `tool_search` result names the exact
callable names with a one-line example for an unambiguous hit,
and a per-turn budget (3 consecutive searches, refusal naming the
activated tools, abort at 6) stops any remaining search loop.
Browser sessions are now closed at `run`/`batch`/`bench harness`/
web-server end (explicit close plus a drop guard for panic paths;
process exits close before exiting), Chromium launches run in
their own process group so the whole tree is stopped, and every
failure path reaps the child and removes its ephemeral profile
dir — no more Chromium trees or scratch dirs outliving the
process. `bench harness --profile` defaults to the CLI default
(Smart); every row note stamps `profile=…`, a bounded `tools=…`
executed sequence, and `git_src=…` (the row `git_sha` now comes
from the build-time stamp, cwd `HEAD` only as fallback).

CortexDB performance round 4 (T1H): fixed the multi-process
contention deficit at its measured root — `Db::open` replay
walked the whole 64 MiB preallocated zero tail per open
(~50 ms × 4 serialized opens dominated the contention
window), so replay/catch-up/hint scans now stop after one
64 KiB zero window (strict scans remain for verify/repair
validation) — plus an epoch fast path for catch-up (no
manifest stat/clone when the COMMITSEQ epoch is unchanged),
cached-handle bounded scans, unobserved-table pre-image
skips, and `pwrite64` commits. Bulk 1M-put transactions no
longer build a transaction overlay for put-only closures
(lazy own index by op position; group overlay skipped when
no writer is queued ahead, with follower closures waiting
out unmaterialized generations). Final interleaved A/B vs
integ `0b07365`, 9 samples/arm/row, load1 median 3.89
(full table in `docs/benchmarks/HISTORY.md`, section "CortexDB vs
SQLite (T1H)"; raw samples in
`bench/cortexdb-bench/results/ab-t1h-samples.jsonl`):

| Workload | CortexDB (HEAD) | SQLite best | Ratio |
| --- | --- | --- | --- |
| 4-process contention (4 × 500 increments) | 0.0144 ms/op | 0.0355 ms/op | 2.47× faster (0b07365: 0.1521 ms/op) |
| 1M puts in one transaction | 0.0009 ms/op | 0.0013 ms/op | 1.51× faster (0b07365: 0.0018 ms/op) |
| Durable single-put (`Full`, 200 B / 20 KB) | 0.179 / 0.502 ms/op | 0.270 / 0.446 ms/op | 1.51× / 0.89× median, overlapping (syscall parity: 1 sync/commit, 20.5 KB vs SQLite 54.8 KB per op) |
| Random point gets, 200 B / 2 KB / 20 KB | 0.0022 / 0.0029 / 0.0045 ms/op | 0.0040 / 0.0052 / 0.0095 ms/op | 1.78× / 1.81× / 2.09× |
| FTS top-10 over 100k docs | 1.04 ms/query | 6.27 ms/query | 6.04× faster |

The three median slowdowns the orchestrator flagged after
T1G (Normal 2 KB, Full 20 B, point-get 20 B) do not
reproduce at 15 interleaved samples/arm (0.96–1.00×,
overlapping ranges). No on-disk format change: a database
written by `0b07365` opens and reads byte-identically on
the new code and vice versa (compat probe, both
directions, identical scan checksum). New torture suite
`contention8`: 8 processes × read-modify-write increments
with one child killed -9 mid-run; recovery requires the
final counter to equal the committed row count exactly.
Public API additions: `segment::scan_frames_fast` and
`segment::scan_frames_upto_file` (segment scan variants).

CortexDB performance round 3 (T1G): bisected the T1F prefix-scan
regression to the batched-scan commit and fixed it (single-pass
scan assembly; frame-grouped batch materialization), cut bulk
1M-put transactions by measured contributors (periodic-snapshot
deferral by one commit, fast overlay hasher with avalanche
finalizer, tx table cache, unobserved-table pre-image skip,
wholesale overlay merge), and capped value-cache admission at
8 KiB (20 KB point gets −47% median in their A/B). Final interleaved
A/B vs integ `5415cad`, 9 samples/arm/row, load1 median 2.37 (full
table in `docs/benchmarks/HISTORY.md`, section "CortexDB vs SQLite (T1G)"):

| Workload | CortexDB (HEAD) | SQLite best | Ratio |
| --- | --- | --- | --- |
| 1k-row prefix scans (vs `NORMAL`-tuned) | 0.0721 ms/op | 0.1092 ms/op | 1.51× faster (5415cad: 0.1136 ms/op) |
| 1M puts in one transaction | 0.0017 ms/op | 0.0013 ms/op | 0.75× (5415cad: 0.35×) |
| Random point gets, 200 B / 2 KB / 20 KB | 0.0018 / 0.0030 / 0.0044 ms/op | 0.0038 / 0.0050 / 0.0088 ms/op | 2.08× / 1.66× / 1.98× |
| Durable single-put (`Full`, 200 B / 20 KB) | 0.168 / 0.438 ms/op | 0.255 / 0.409 ms/op | 1.52× / 0.93× |
| FTS top-10 over 100k docs | 1.35 ms/query | 8.14 ms/query | 6.02× faster |

No on-disk format change: a database written by `5415cad` opens
and reads byte-identically on the new code and vice versa
(verified both directions). Periodic snapshots are now taken
after the commit following the one that crossed the cadence
threshold instead of inside it; durability of every commit is
unchanged. Public API additions: `db::FastHasher` (named by the
`OverlayMap` alias) and `cache::MAX_CACHED_VALUE_BYTES`.

## v0.11.0 — 2026-12-15

Wave 3: the session, memory and schedule stores move onto CortexDB; the browser
surface is consolidated behind one CDP engine with per-request SSRF interception;
the proactive agent runs a real read-only research loop; multi-agent spawning is
consolidated on one substrate; CortexDB is benchmarked against SQLite in an
excluded bench crate and got a performance round.

CortexDB vs SQLite (WAL, same keys and values, 200 B values unless noted, medians
of 3 interleaved repeats on the shared development host, 2026-12-15; full table,
method and raw files in `docs/BENCHMARKS.md`, section "CortexDB vs SQLite"):

| Workload | CortexDB | SQLite | Ratio |
| --- | --- | --- | --- |
| `Normal` single-row commits (vs `synchronous=NORMAL`) | 328,637 ops/s | 67,860 ops/s | 4.84× faster |
| FTS top-10 over 100k documents (vs FTS5) | 0.82 ms/query | 6.33 ms/query | 7.7× faster |
| Random point gets | 479,757 ops/s | 252,467 ops/s | 1.90× faster (3.08× at 20 B) |
| 1k-row prefix scans | 14,019 ops/s | 7,267 ops/s | 1.93× faster |
| Durable single-row commits (`Full` vs `synchronous=FULL`) | 3,125 ops/s | 3,952 ops/s | 0.79× (slower) |
| 1M puts in one transaction | 274,200 ops/s | 783,289 ops/s | 0.35× (slower) |

Cold open of 1M keys with a snapshot: 126.2 ms (replay without snapshot 483.8 ms).
The torture suite passed after the performance round (kill -9 50/50 rounds, power-cut
36/36, multi-process contention under forced compaction, fuzzed recovery 200/200).

### Upgrade notes (behaviour changes)

- **Stores now live in CortexDB dirs.** Sessions, memory and schedule data move
  from the legacy single files to `<legacy-path>.cdb/` directories (schedule:
  `schedule.cdb` in the data dir). On first open the legacy file is copied to
  `<path>.pre-cortexdb.bak` (mode `0600` on Unix; `.cdb` dirs are `0700`), rows
  are copied in verified, resumable batches, and only after verification is the
  legacy file renamed onto the backup path. Rollback = restore the `.bak` file
  and run the previous binary. Empty or whitespace-only legacy files are backed
  up and start a fresh db; other unparseable legacy files still fail closed,
  naming the backup path. **No SQLite importer**: a legacy SQLite file is
  preserved byte-identical as the `.bak` backup and the db starts empty.
- **Session search is token-based now.** Substring-only queries that matched
  under the old whole-file scan can miss; token-query ranking and snippets are
  unchanged (pinned by a fixture parity test). Deleting a session keeps its
  tool-effect ledger rows for audit; session-scoped ledger reads still report
  the session as gone.
- **Memory recall scores can shift slightly** (full-index BM25 statistics,
  diacritic/CJK folding in the CortexDB FTS tokenizer: schön = schon,
  Straße = strasse; CJK bigrams). Playbook outcome bumps are per-bullet
  transactions and embedding backfill is all-or-nothing. Schedule jobs keep
  their `created_at` across restarts (legacy jobs are stamped once at
  migration); recording a run for an unknown job at the store level is a no-op
  (the registry still rejects it).
- **Browser tools consolidated (8 model-facing).** `browser.click`,
  `browser.type`, `browser.goto`, `browser.act`, `browser.tabs`,
  `browser.new_tab`, `browser.switch_tab`, `browser.close_tab` and the
  stateless `browser.screenshot` were removed; their actions live in
  `browser.cua` (approval required, batched, irreversible labels such as
  submit/pay/delete/send/publish/grant return `needs_confirmation` without
  executing). The model-facing set is now `browser.open`, `browser.open_profile`,
  `browser.snapshot`, `browser.cua`, `browser.screenshot`, `browser.eval`,
  `browser.close`, `browser.fetch`. `browser.open` is ephemeral-only;
  `browser.open_profile` (approval required) opens a persistent logged-in
  profile by name, confined to `<data-dir>/browser-profiles/<name>`. Every
  HTTP(S) request inside Chromium (redirects and subresources included) now
  passes the SSRF guard via CDP Fetch interception, and non-http(s) requests
  are blocked. Residuals: WebSocket connections opened by page JavaScript and
  DNS rebinding (a public name resolving to a private IP) are not covered —
  hostnames are not pinned in the renderer. Snapshot and cua results carry
  `untrusted_page_content: true` with control characters stripped.
- **Proactive v2.** Responsibilities gain `cron` + IANA `zone`, per-responsibility
  `interval_secs`, `tier` (`scan`/`deep`), `daily_token_cap`, `tags`,
  `quiet_hours`, `paused_reason` and a no-accept counter; cards gain sourced
  excerpts (≤500 chars), `run_id`, expiry and execution-session tracking; every
  run writes a `ProactiveRunRecord` (capped at 500). The loop runs real
  read-only research turns from the web process: one 60 s ticker starts with the
  server when a persistent store is attached and enabled, tokens are reserved
  before each run (4,000 scan / 16,000 deep) against the daily budget and the
  per-responsibility cap, usage is reconciled after the turn, and a
  responsibility auto-pauses after 30 consecutive runs without an accepted
  card. `run-now` without a manual title/summary runs the real loop.
  `PRIMECORTEX_PROACTIVE_CHECK_TIMEOUT_SECS` (default 600) bounds one check.
  v1 `proactive.json` loads losslessly into v2.
- **Multi-agent consolidation (no user-visible change intended).** Wave, team,
  autonomous and RLM child turns now go through one delegation substrate;
  assistants/teams/handoff stores share one atomic JSON helper (temp +
  `sync_all` + rename, `0600`, fail-closed on corrupt files). Store IO error
  texts are unified (`serialize/write {path}`).

### Added

- **CortexDB-backed stores**: `SessionStore` (one tx per `save`, ledger
  single-key tx ops, `Durability::Full`), `MemoryStore` (FTS + tag/entity/
  relation index candidates, `rank.rs` scoring unchanged), and `FileJobStore`
  (`schedule.cdb`, `previous_tick` persisted on every tick). Migration is
  batch-copied, verified (counts, spot keys, counters, ledger chain) and
  resumable; a failed copy leaves the legacy file and a `copying` marker for
  the next open.
- **Browser**: `browser.open_profile`, session `browser.screenshot` (read-only),
  snapshot refs with `box:[x,y,w,h]`, cua batch-halt on irreversible labels and
  preserved prior results on hard errors.
- **Proactive**: run-now loop closure, approve tracking
  (`Executing`/`Done`/`Failed`, interrupted executions reaped), run records and
  `next_due_unix` in `GET /api/proactive`, cron/zone triggers with deterministic
  jitter, quiet hours and single-run catch-up.
- **Benchmark harness**: `bench/cortexdb-bench` (own workspace, excluded from the
  product workspace and release; the product `Cargo.lock` gains no
  rusqlite/libsqlite3-sys entry) — CortexDB-vs-SQLite matrix plus a torture
  suite (kill-9 rounds, power-cut via `IoHook`, multi-process contention,
  fuzzed recovery) and profiling modes (`--only GROUP`, `examples/profile*.rs`).
- **CortexDB performance round**: a shared, memory-mapped commit-sequence file
  (`COMMITSEQ` in every db dir, `memmap2`) lets reads skip catch-up and take no
  write lock when no process committed since; fewer syscalls and clones per
  commit; move-based bulk apply; dense-array BM25 scoring (results identical to
  the previous scorer on a seeded 10k-document corpus).
- **CortexDB API** (additive): `Db::verify()` (full read-only verification scan
  with a `VerifyReport`), `repair(true)` now scans every segment and reports what
  it truncated, and last-term prefix search (`search_text_term_prefix`, capped
  expansion over folded terms). Fast open stays lazy: a damaged frame in a closed,
  hint-covered segment is detected when it is read (never returned as data).

### Tests

1610 workspace tests pass (`cargo test --workspace`, 72 suites), up from 1514 in v0.10.0; `cargo test -p primecortex-db` green three times in a row.

## v0.10.0 — 2026-12-15

Security and correctness release from a full internal review (waves W1 and W2), plus the first version of CortexDB,
the embedded pure-Rust database the stores move to in the next release.

### Upgrade notes (behaviour changes)

- **Web auth is fail-closed off loopback.** `primecortex web` refuses to bind a non-loopback address without
  authentication: set `PRIMECORTEX_WEB_TOKEN` (or OIDC / pairing), or pass `--insecure-no-auth` deliberately. The
  Docker image binds `0.0.0.0`, so containers need `PRIMECORTEX_WEB_TOKEN`.
- **Host allowlist.** Requests with an unexpected `Host` header get `421`. Allowed: loopback names, the bind address,
  the host of `PRIMECORTEX_PUBLIC_URL`, and `PRIMECORTEX_WEB_ALLOWED_HOSTS` (comma-separated, e.g. LAN or reverse-proxy
  hostnames). The team compose file sets it for the hub.
- **WebSockets use single-use tickets** (`POST /api/ws-ticket`, scopes `terminal` / `browser` / `live`, 60 s);
  `?token=` is no longer accepted. The bundled web UI mints tickets itself.
- **Webhooks fail closed** (`503`) without a configured secret; signatures are HMAC-SHA256 over `timestamp.body` with a
  ±300 s window. Routines that need the old body-only signature set `legacy_signature`.
- **`full_auto` needs a step-up** (`POST /api/auth/step-up`, valid 5 min) or `PRIMECORTEX_ALLOW_FULL_AUTO=1`; changes
  are recorded in `web-audit.jsonl`.
- **Learning is opt-in**: `--learning`, `PRIMECORTEX_LEARNING=1` or `learning = true` in the config. Installed skills
  are injected either way.
- **Skill promotion needs evidence for that skill**: `primecortex eval bench --skill NAME` records an A/B run (no skills
  vs. only this skill) bound to the SHA-256 of its `SKILL.md`; `skills promote NAME --run ID` refuses fake-provider,
  unbound, foreign-skill or outdated runs and requires arm B above the threshold and above arm A.
  `--force-unverified` is the only bypass and marks the skill unverified.
- **Strict CLI parsing**: unknown flags and invalid numeric values exit `2` naming the flag; `<command> --help` prints
  that command's usage.
- **Workspace hooks need trust**: `.primecortex/hooks.toml` loads only for workspaces added with `primecortex trust`.
- **Strict Content-Security-Policy** in the web UI (`script-src 'self'`); canvas artifacts render through
  `/ui/canvas/{id}` with their own sandboxed policy; the web fonts are self-hosted (no Google Fonts requests).
- **Web turns** stop after `PRIMECORTEX_WEB_TURN_IDLE_SECS` (default 600) without any activity, approval waits
  excluded, or after `PRIMECORTEX_WEB_TURN_TIMEOUT_SECS` (default 3600) in total.

### Added

- **CortexDB** (`crates/primecortex-db`): log-structured embedded database with multi-process safe commits and
  catch-up, crash recovery (tested by truncating the log at every byte offset), segment-selective and full compaction
  with writer throttling, versioned CRC-checked snapshots and hint files, full-text search (BM25, diacritic folding,
  CJK bigrams) and vector search (cosine). Not yet used by the session and memory stores (next release).
  `examples/quickbench`, release build on the development host, no SQLite comparison yet: cold open with snapshot
  9.5 ms for 100k keys and 90.6 ms for 1M keys, against 46.4 ms and 524 ms for a full log replay.
- `primecortex eval bench --skill`, `primecortex learning report`, `primecortex trust` / `untrust`.
- Web: rate limits, request body limits (2 MiB JSON, 64 MiB uploads, 1 MiB webhooks), security headers, audit log.
- CI: Windows build + smoke, Docker build + smoke, MSRV 1.89 check, cargo-deny, web UI check; job time limits; a check
  that tests leave no data directory in the checkout.

### Fixed

- **Web**: reflected XSS in the plugin OAuth callback; Host and Origin checks on mutating requests; cookie, session and
  OIDC handling; step-up for provider base URLs and MCP commands; the web UI split into ES modules without inline
  scripts or handlers, with escaping and URL sanitizing at every sink.
- **Agent core**: one decision order for rules, guardrails and approvals; pre-tool hooks fail closed with timeouts;
  honest `mutates` flags for the core tools; Code Mode inner tool calls go through the approval gate on every
  surface; compaction keeps tool calls and results together; session token budget, `max_output_tokens` and default
  reasoning effort `high`; checkpoints fail closed; redaction gaps closed; a failing session sink no longer loses a
  successful turn.
- **Tools**: one capped process runner with process-group kill for shell, git, LSP, media and voice tools; wider
  environment scrubbing; PTY session limits; bounded ZIP/PDF inflation; symlink-safe walkers and reads; approval-gated
  browser computer use; Chromium `--no-sandbox` only when running as root (or with an explicit opt-in).
- **Providers**: shared HTTP client, `Retry-After` handling, fallback only on transient errors, correct stream
  termination for Vertex/Gemini and Azure Foundry, Anthropic budget clamp and thinking-signature replay, OAuth PKCE and a
  locked token store.
- **Gateways and TUI**: gateway authentication and limits; TUI file I/O off the event loop with confined paths.
- **Orchestration**: bounded autonomous turns, RLM spawns and delegations; PID identity checks before signalling;
  ACP host-filesystem confinement; honest A2A cards with per-task cancel; vault rollback confinement and verified
  team-sync entries.
- **Infrastructure**: Docker image runs as a non-root user with a pinned toolchain; compose files require a web token
  and bind published ports to loopback; Windows builds are warning-free.

### Tests

1514 workspace tests pass (`cargo test --workspace`, 65 suites), up from 1266 after the first review wave (82646e5).
