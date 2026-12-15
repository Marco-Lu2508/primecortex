# Changelog

All notable changes to PrimeCortex. Numbers are measured, with the setup named next to them.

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
